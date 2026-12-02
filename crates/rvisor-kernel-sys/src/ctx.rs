//! Non-generic syscall execution context ([`SyscallCtx`]) and object-safe
//! guest memory interface ([`GuestMm`]).
//!
//! [`GuestMm`] erases the `P: Platform` type parameter of [`MmManager<P>`] so
//! the build-time generated `SYSCALL_TABLE_*` arrays store plain non-generic
//! function pointers (`fn(&mut SyscallCtx<'_>, &SyscallArgs) -> SyscallOutcome`).

use std::sync::{Arc, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{KernelSigAction, SigSet, SignalStack};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, FpStateLayout};
use rvisor_kernel_core::kind::{AddressSpace, FileContent, FsContext, Task, ThreadGroup};
use rvisor_kernel_core::{Access, Platform, SpaceId};
use rvisor_kernel_fs::{EpollEvent, FdTable, ProcMemory, Vfs};
use rvisor_kernel_mm::{
    DeviceMapping, FaultError, FaultResolution, Madvise, MappingFlags, MmError, MmManager,
    NamedVmaInfo, PinnedGuestBacking, ResolvedGuestWord, SharedFutexBacking, VmaInfo, VmaOrigin,
    prot_from_abi,
};
use rvisor_kernel_net::sockabi::{LinuxSockAddr, decode_sockaddr, encode_sockaddr};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::TaskTables;

use crate::process::Kernel;

/// Non-faulting `u32` reader handed out by [`GuestMm::with_resident_u32_reader`].
pub type GuestU32Reader<'a> = dyn Fn(u64) -> Option<u32> + 'a;

/// Non-faulting `u32` compare-exchange callback handed out by [`GuestMm::with_writable_u32_word`].
pub type GuestU32Cas<'a> = dyn Fn(u64, u32, u32) -> Option<Result<u32, u32>> + 'a;

/// Object-safe interface to guest virtual memory management (`rvisor-kernel-mm`).
///
/// Implemented automatically for [`MmManager<P>`] for every [`Platform`].
pub trait GuestMm: Send + Sync {
    /// Target guest ISA (`ArchKind::Arm64` or `ArchKind::X86_64`).
    fn arch(&self) -> ArchKind;

    /// Fixed Rule H2 guest address-space layout.
    fn layout(&self) -> AddressSpaceLayout;

    /// Layout of the FP state the platform carries (`PlatformCaps::fp_state`).
    fn fp_layout(&self) -> FpStateLayout {
        match self.arch() {
            ArchKind::Arm64 => rvisor_kernel_arch::arm64::DEFAULT_FP_LAYOUT,
            ArchKind::X86_64 => rvisor_kernel_arch::x86_64::FXSAVE_FP_LAYOUT,
        }
    }

    /// Linux `brk(2)` with Linux failure semantics (returns unchanged break on failure).
    fn brk(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        new_brk: u64,
    ) -> Result<u64, MmError>;

    /// Query the current program break without modifying it.
    fn current_brk(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError>;

    /// Start of the program break (`brk_start`).
    fn brk_start(&self, _as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        Err(MmError::Unsupported)
    }

    /// Bytes of private writable non-stack mappings (Linux `mm->data_vm`).
    fn data_vm(&self, _as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        Err(MmError::Unsupported)
    }

    /// Total mapped virtual bytes across all user VMAs (Linux `mm->total_vm`).
    fn total_vm(&self, _as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        Err(MmError::Unsupported)
    }

    /// Bytes currently mapped in `[start, end)` (for `MAP_FIXED` replacement accounting).
    fn mapped_bytes_in_range(
        &self,
        _as_handle: Handle<AddressSpace>,
        _start: u64,
        _end: u64,
    ) -> Result<u64, MmError> {
        Err(MmError::Unsupported)
    }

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

    /// Like [`Self::mmap_anonymous_abi`], attaching optional `/proc/<pid>/maps` [`VmaOrigin`].
    #[allow(clippy::too_many_arguments)]
    fn mmap_anonymous_abi_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        _origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        self.mmap_anonymous_abi(thread, as_handle, addr, len, prot_bits, flags)
    }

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

    /// Linux file-backed `mmap(2)` over an F3 `FileContent` (raw `PROT_*` / `MAP_*` bits).
    /// `may_write == false` (a shared map of a read-only fd) makes `mprotect(PROT_WRITE)` fail.
    #[allow(clippy::too_many_arguments)]
    fn mmap_file_abi(
        &self,
        _thread: &RegisteredThread,
        _as_handle: Handle<AddressSpace>,
        _addr: u64,
        _len: u64,
        _prot_bits: u32,
        _flags: u32,
        _file_content: Handle<FileContent>,
        _file_offset: u64,
        _may_write: bool,
    ) -> Result<u64, MmError> {
        Err(MmError::Unsupported)
    }

    /// Like [`Self::mmap_file_abi`], attaching optional `/proc/<pid>/maps` [`VmaOrigin`].
    #[allow(clippy::too_many_arguments)]
    fn mmap_file_abi_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
        may_write: bool,
        _origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        self.mmap_file_abi(
            thread,
            as_handle,
            addr,
            len,
            prot_bits,
            flags,
            file_content,
            file_offset,
            may_write,
        )
    }

    /// `MAP_SHARED` mapping of a host device descriptor (see [`MmManager::mmap_device`]).
    #[allow(clippy::too_many_arguments)]
    fn mmap_device_abi(
        &self,
        _thread: &RegisteredThread,
        _as_handle: Handle<AddressSpace>,
        _addr: u64,
        _len: u64,
        _prot_bits: u32,
        _flags: u32,
        _may_write: bool,
        _map: DeviceMapping,
    ) -> Result<u64, MmError> {
        Err(MmError::Unsupported)
    }

    /// Like [`Self::mmap_device_abi`], attaching optional `/proc/<pid>/maps` [`VmaOrigin`].
    #[allow(clippy::too_many_arguments)]
    fn mmap_device_abi_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        may_write: bool,
        map: DeviceMapping,
        _origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        self.mmap_device_abi(
            thread, as_handle, addr, len, prot_bits, flags, may_write, map,
        )
    }

    /// Linux `madvise(2)` range operations (see [`MmManager::madvise`]).
    fn madvise(
        &self,
        _thread: &RegisteredThread,
        _as_handle: Handle<AddressSpace>,
        _addr: u64,
        _len: u64,
        _op: Madvise,
    ) -> Result<(), MmError> {
        Err(MmError::Unsupported)
    }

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

    /// Platform address-space id backing `as_handle`.
    fn platform_space(&self, as_handle: Handle<AddressSpace>) -> Result<SpaceId, MmError> {
        let _ = as_handle;
        Err(MmError::Unsupported)
    }

    /// Guest address of the vDSO mapped into every address space (`AT_SYSINFO_EHDR`).
    fn vdso_base(&self) -> Option<u64> {
        None
    }

    /// Fresh address space holding only the Rule H2 trampoline and vDSO pages (`execve`).
    fn create_address_space(
        &self,
        thread: &RegisteredThread,
    ) -> Result<Handle<AddressSpace>, MmError> {
        let _ = thread;
        Err(MmError::Unsupported)
    }

    /// Copy-on-write child of `parent` (`fork`).
    fn fork_address_space(
        &self,
        thread: &RegisteredThread,
        parent: Handle<AddressSpace>,
    ) -> Result<Handle<AddressSpace>, MmError> {
        let _ = (thread, parent);
        Err(MmError::Unsupported)
    }

    /// Take a shared reference on `as_handle` (`CLONE_VM`).
    fn get_address_space(&self, as_handle: Handle<AddressSpace>) -> Result<(), MmError> {
        let _ = as_handle;
        Err(MmError::Unsupported)
    }

    /// Drop a reference on `as_handle`, destroying it with the last one.
    fn put_address_space(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
    ) -> Result<(), MmError> {
        let _ = (thread, as_handle);
        Err(MmError::Unsupported)
    }

    /// Resolve the guest `u32` at `uaddr` to its resident backing (`None` if not
    /// resident) for a futex value check. Call with no kernel lock held.
    /// The default (no extent-backed memory) fails futex value checks with `EINVAL`.
    /// Resolve the stable backing identity for a non-private (`!FUTEX_PRIVATE_FLAG`)
    /// futex at `uaddr`. Returns `Ok(None)` if an anonymous `MAP_SHARED` page is not
    /// yet materialized (fault in outside all locks and retry).
    fn resolve_shared_futex_key(
        &self,
        _as_handle: Handle<AddressSpace>,
        _uaddr: u64,
    ) -> Result<Option<SharedFutexBacking>, MmError> {
        Err(MmError::Unsupported)
    }

    fn resolve_guest_word(
        &self,
        _as_handle: Handle<AddressSpace>,
        _uaddr: u64,
    ) -> Result<Option<ResolvedGuestWord>, MmError> {
        Err(MmError::Unsupported)
    }

    /// Non-faulting load of a resolved word, safe under `LockLevel::FutexBucket`.
    fn load_resolved_u32(&self, _word: &ResolvedGuestWord) -> Option<u32> {
        None
    }

    /// Run `f` with a non-faulting `u32` reader while the address space's active
    /// map is held shared (no remap or CoW break interleaves); `f` must not block.
    fn with_resident_u32_reader(
        &self,
        _as_handle: Handle<AddressSpace>,
        _f: &mut dyn FnMut(&GuestU32Reader<'_>),
    ) -> Result<(), MmError> {
        Err(MmError::Unsupported)
    }

    /// Resolve a resident, readable+writable guest `u32` word at `uaddr` and run `f`
    /// with non-faulting `(load, cas)` callbacks safe under `LockLevel::FutexBucket`
    /// (for `FUTEX_WAKE_OP`). Returns `Ok(false)` if the page is not currently
    /// resident with read+write protection (caller faults in via `handle_fault(Write)`
    /// outside all locks and retries).
    fn with_writable_u32_word(
        &self,
        _as_handle: Handle<AddressSpace>,
        _uaddr: u64,
        _f: &mut dyn FnMut(&GuestU32Reader<'_>, &GuestU32Cas<'_>),
    ) -> Result<bool, MmError> {
        Err(MmError::Unsupported)
    }

    /// The ELF loader's view of this memory manager (for `execve`).
    fn elf_mm(&self) -> Option<&dyn crate::elf::ElfMm> {
        None
    }

    /// Current mappings of `as_handle` in address order (`/proc/<pid>/maps`).
    fn list_vmas(&self, _as_handle: Handle<AddressSpace>) -> Result<Vec<VmaInfo>, MmError> {
        Err(MmError::Unsupported)
    }

    /// Current mappings of `as_handle` with [`VmaOrigin`] metadata in address order.
    fn list_vmas_with_origins(
        &self,
        as_handle: Handle<AddressSpace>,
    ) -> Result<Vec<NamedVmaInfo>, MmError> {
        Ok(self
            .list_vmas(as_handle)?
            .into_iter()
            .map(|vma| NamedVmaInfo { vma, origin: None })
            .collect())
    }

    /// Materialize and pin `[addr, addr + len)` as a single contiguous backing extent.
    fn pin_backing(
        &self,
        _as_handle: Handle<AddressSpace>,
        _addr: u64,
        _len: u64,
        _write: bool,
    ) -> Result<PinnedGuestBacking, MmError> {
        Err(MmError::Unsupported)
    }
}

/// [`ProcMemory`] over a [`GuestMm`], for [`Vfs::set_proc_memory`]. Weak, so the
/// VFS does not keep guest memory alive after the sandbox drops its manager.
pub struct GuestMmProcView(pub Weak<dyn GuestMm>);

impl ProcMemory for GuestMmProcView {
    fn vmas(&self, space: Handle<AddressSpace>) -> Vec<VmaInfo> {
        self.0
            .upgrade()
            .and_then(|mm| mm.list_vmas(space).ok())
            .unwrap_or_default()
    }

    fn named_vmas(&self, space: Handle<AddressSpace>) -> Vec<NamedVmaInfo> {
        self.0
            .upgrade()
            .and_then(|mm| mm.list_vmas_with_origins(space).ok())
            .unwrap_or_default()
    }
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
    fn fp_layout(&self) -> FpStateLayout {
        MmManager::platform(self).caps().fp_state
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
    fn brk_start(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        MmManager::brk_start(self, as_handle)
    }

    #[inline]
    fn data_vm(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        MmManager::data_vm(self, as_handle)
    }

    #[inline]
    fn total_vm(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        MmManager::total_vm(self, as_handle)
    }

    #[inline]
    fn mapped_bytes_in_range(
        &self,
        as_handle: Handle<AddressSpace>,
        start: u64,
        end: u64,
    ) -> Result<u64, MmError> {
        MmManager::mapped_bytes_in_range(self, as_handle, start, end)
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
    fn mmap_anonymous_abi_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        MmManager::mmap_anonymous_abi_with_origin(
            self, thread, as_handle, addr, len, prot_bits, flags, origin,
        )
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
    fn mmap_file_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
        may_write: bool,
    ) -> Result<u64, MmError> {
        self.mmap_file_abi_with_origin(
            thread,
            as_handle,
            addr,
            len,
            prot_bits,
            flags,
            file_content,
            file_offset,
            may_write,
            None,
        )
    }

    #[inline]
    fn mmap_file_abi_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
        may_write: bool,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        let extra = if may_write {
            MappingFlags::default()
        } else {
            MappingFlags::NO_MAYWRITE
        };
        MmManager::mmap_file_ext_with_origin(
            self,
            thread,
            as_handle,
            addr,
            len,
            prot_from_abi(prot_bits)?,
            flags,
            file_content,
            file_offset,
            extra,
            origin,
        )
    }

    #[inline]
    fn mmap_device_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        may_write: bool,
        map: DeviceMapping,
    ) -> Result<u64, MmError> {
        MmManager::mmap_device(
            self,
            thread,
            as_handle,
            addr,
            len,
            prot_from_abi(prot_bits)?,
            flags,
            may_write,
            map,
        )
    }

    #[inline]
    fn mmap_device_abi_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        may_write: bool,
        map: DeviceMapping,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        MmManager::mmap_device_with_origin(
            self,
            thread,
            as_handle,
            addr,
            len,
            prot_from_abi(prot_bits)?,
            flags,
            may_write,
            map,
            origin,
        )
    }

    #[inline]
    fn madvise(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        op: Madvise,
    ) -> Result<(), MmError> {
        MmManager::madvise(self, thread, as_handle, addr, len, op)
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
    fn pin_backing(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        write: bool,
    ) -> Result<PinnedGuestBacking, MmError> {
        MmManager::pin_backing(self, as_handle, addr, len, write)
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

    fn platform_space(&self, as_handle: Handle<AddressSpace>) -> Result<SpaceId, MmError> {
        MmManager::platform_space(self, as_handle)
    }

    fn vdso_base(&self) -> Option<u64> {
        MmManager::vdso_base(self)
    }

    fn create_address_space(
        &self,
        thread: &RegisteredThread,
    ) -> Result<Handle<AddressSpace>, MmError> {
        MmManager::create_address_space(self, thread)
    }

    fn fork_address_space(
        &self,
        thread: &RegisteredThread,
        parent: Handle<AddressSpace>,
    ) -> Result<Handle<AddressSpace>, MmError> {
        MmManager::fork_cow(self, thread, parent)
    }

    fn get_address_space(&self, as_handle: Handle<AddressSpace>) -> Result<(), MmError> {
        MmManager::inc_ref(self, as_handle).map(|_| ())
    }

    fn put_address_space(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
    ) -> Result<(), MmError> {
        MmManager::dec_ref(self, thread, as_handle).map(|_| ())
    }

    #[inline]
    fn resolve_shared_futex_key(
        &self,
        as_handle: Handle<AddressSpace>,
        uaddr: u64,
    ) -> Result<Option<SharedFutexBacking>, MmError> {
        MmManager::resolve_shared_futex_key(self, as_handle, uaddr)
    }

    #[inline]
    fn resolve_guest_word(
        &self,
        as_handle: Handle<AddressSpace>,
        uaddr: u64,
    ) -> Result<Option<ResolvedGuestWord>, MmError> {
        MmManager::resolve_guest_word(self, as_handle, uaddr)
    }

    #[inline]
    fn load_resolved_u32(&self, word: &ResolvedGuestWord) -> Option<u32> {
        MmManager::load_resolved_u32(self, word)
    }

    #[inline]
    fn with_resident_u32_reader(
        &self,
        as_handle: Handle<AddressSpace>,
        f: &mut dyn FnMut(&GuestU32Reader<'_>),
    ) -> Result<(), MmError> {
        MmManager::with_resident_u32_reader(self, as_handle, |load| f(load))
    }

    #[inline]
    fn with_writable_u32_word(
        &self,
        as_handle: Handle<AddressSpace>,
        uaddr: u64,
        f: &mut dyn FnMut(&GuestU32Reader<'_>, &GuestU32Cas<'_>),
    ) -> Result<bool, MmError> {
        MmManager::with_writable_u32_word(self, as_handle, uaddr, |load, cas| f(load, cas))
            .map(|opt| opt.is_some())
    }

    #[inline]
    fn elf_mm(&self) -> Option<&dyn crate::elf::ElfMm> {
        Some(self)
    }

    #[inline]
    fn list_vmas(&self, as_handle: Handle<AddressSpace>) -> Result<Vec<VmaInfo>, MmError> {
        MmManager::list_vmas(self, as_handle)
    }

    #[inline]
    fn list_vmas_with_origins(
        &self,
        as_handle: Handle<AddressSpace>,
    ) -> Result<Vec<NamedVmaInfo>, MmError> {
        MmManager::list_vmas_with_origins(self, as_handle)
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
    /// x86-64 with an XSAVE platform layout: the image `rt_sigreturn` restored, whose
    /// extended components `TaskFpState` cannot hold. `None` means they are initialised.
    pub fp_xstate: Option<Vec<u8>>,
    /// Optional Virtual Filesystem (`rvisor-kernel-fs`) attached to this sandbox.
    pub vfs: Option<&'a Vfs>,
    /// Optional per-process file descriptor table (`rvisor-kernel-fs`).
    pub fd_table: Option<&'a Arc<FdTable>>,
    /// Optional process filesystem context (`root`, `cwd`, `umask`).
    pub fs_ctx: Option<Handle<FsContext>>,
    /// Optional networking subsystem (`rvisor-kernel-net`) attached to this sandbox.
    pub net: Option<&'a Arc<NetSubsystem>>,
    /// Sandbox-wide process state (task spawning, vCPU kicks); `None` in single-task tests.
    pub kernel: Option<&'a Arc<Kernel>>,
}

impl SyscallCtx<'_> {
    /// Target guest ISA (`ArchKind::Arm64` or `ArchKind::X86_64`).
    #[inline]
    pub fn arch(&self) -> ArchKind {
        self.mm.arch()
    }

    /// Copy bytes from guest virtual memory into `dst`, mapping `MmError` to [`Errno`].
    #[inline]
    pub fn copy_in(&self, guest_addr: u64, dst: &mut [u8]) -> Result<(), Errno> {
        self.mm
            .copy_in(self.address_space, guest_addr, dst)
            .map_err(MmError::to_errno)
    }

    /// Copy up to `dst.len()` bytes from guest virtual memory into `dst`, returning the
    /// number of bytes copied before a fault (`Ok(n)` with `n > 0` on a partial copy
    /// before `Fault`/`BusError`, or `Err(errno)` if 0 bytes could be copied).
    #[inline]
    pub fn copy_in_partial(&self, guest_addr: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        match self.mm.copy_in(self.address_space, guest_addr, dst) {
            Ok(()) => Ok(dst.len()),
            Err(MmError::Fault { copied, .. } | MmError::BusError { copied, .. }) if copied > 0 => {
                Ok(copied)
            }
            Err(err) => Err(err.to_errno()),
        }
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

    /// Read a little-endian `u32` from guest memory.
    #[inline]
    pub fn read_u32(&self, guest_addr: u64) -> Result<u32, Errno> {
        let mut buf = [0u8; 4];
        self.copy_in(guest_addr, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    /// Write a little-endian `u32` to guest memory.
    #[inline]
    pub fn write_u32(&self, guest_addr: u64, val: u32) -> Result<(), Errno> {
        self.copy_out(guest_addr, &val.to_le_bytes())
    }

    /// Read a little-endian `i32` from guest memory.
    #[inline]
    pub fn read_i32(&self, guest_addr: u64) -> Result<i32, Errno> {
        let mut buf = [0u8; 4];
        self.copy_in(guest_addr, &mut buf)?;
        Ok(i32::from_le_bytes(buf))
    }

    /// Write a little-endian `i32` to guest memory.
    #[inline]
    pub fn write_i32(&self, guest_addr: u64, val: i32) -> Result<(), Errno> {
        self.copy_out(guest_addr, &val.to_le_bytes())
    }

    /// Read a NUL-terminated byte string of length at most `max_len` (excluding NUL)
    /// from guest memory without reading past a mapped page boundary before NUL.
    pub fn read_c_string(&self, guest_addr: u64, max_len: usize) -> Result<Vec<u8>, Errno> {
        if guest_addr == 0 {
            return Err(Errno::EFAULT);
        }
        let page_size = self.mm.layout().page_size.max(1);
        let max_scan = max_len.saturating_add(1);
        let mut out = Vec::new();
        let mut buf = [0u8; 256];

        while out.len() < max_scan {
            let cur = guest_addr
                .checked_add(out.len() as u64)
                .ok_or(Errno::EFAULT)?;
            let page_rem = (page_size - (cur % page_size)) as usize;
            let n = (max_scan - out.len()).min(page_rem).min(buf.len());
            self.copy_in(cur, &mut buf[..n])?;
            if let Some(nul_pos) = buf[..n].iter().position(|&b| b == 0) {
                out.extend_from_slice(&buf[..nul_pos]);
                return Ok(out);
            }
            out.extend_from_slice(&buf[..n]);
        }

        Err(Errno::ENAMETOOLONG)
    }

    /// Read and decode a Linux `struct sockaddr_*` of `len` bytes from guest memory.
    pub fn read_sockaddr(&self, guest_addr: u64, len: u32) -> Result<LinuxSockAddr, Errno> {
        const MAX_SOCKADDR_LEN: usize = 128;
        let len_usize = len as usize;
        if len_usize > MAX_SOCKADDR_LEN {
            return Err(Errno::EINVAL);
        }
        let mut buf = [0u8; MAX_SOCKADDR_LEN];
        if len_usize > 0 {
            self.copy_in(guest_addr, &mut buf[..len_usize])?;
        }
        decode_sockaddr(&buf[..len_usize])
    }

    /// Encode and write `addr` to guest `(addr_ptr, len_ptr)` honoring POSIX/Linux
    /// truncation (copying at most `*len_ptr` bytes while writing full untruncated
    /// `socklen_t` back to `len_ptr`).
    pub fn write_sockaddr(
        &self,
        addr_ptr: u64,
        len_ptr: u64,
        addr: &LinuxSockAddr,
    ) -> Result<(), Errno> {
        let user_len = self.read_i32(len_ptr)?;
        if user_len < 0 {
            return Err(Errno::EINVAL);
        }
        let (encoded, full_len) = encode_sockaddr(addr, user_len as usize);
        if !encoded.is_empty() {
            self.copy_out(addr_ptr, &encoded)?;
        }
        self.write_u32(len_ptr, full_len)
    }

    /// Wire size in bytes of `struct epoll_event` for the active guest architecture
    /// (16 bytes aligned on `arm64`, 12 bytes packed on `x86_64`).
    #[inline]
    pub fn epoll_event_size(&self) -> usize {
        match self.arch() {
            ArchKind::Arm64 => rvisor_kernel_abi::arm64::EpollEvent::SIZE,
            ArchKind::X86_64 => rvisor_kernel_abi::x86_64::EpollEvent::SIZE,
        }
    }

    /// Read an architecture-appropriate `struct epoll_event` from guest memory
    /// (16-byte aligned on `arm64`, 12-byte packed on `x86_64`).
    pub fn read_epoll_event(&self, guest_addr: u64) -> Result<EpollEvent, Errno> {
        match self.arch() {
            ArchKind::Arm64 => {
                let mut buf = [0u8; rvisor_kernel_abi::arm64::EpollEvent::SIZE];
                self.copy_in(guest_addr, &mut buf)?;
                let raw = rvisor_kernel_abi::arm64::EpollEvent::from_le_bytes(buf);
                Ok(EpollEvent {
                    events: raw.events(),
                    data: raw.data(),
                })
            }
            ArchKind::X86_64 => {
                let mut buf = [0u8; rvisor_kernel_abi::x86_64::EpollEvent::SIZE];
                self.copy_in(guest_addr, &mut buf)?;
                let raw = rvisor_kernel_abi::x86_64::EpollEvent::from_le_bytes(buf);
                Ok(EpollEvent {
                    events: raw.events(),
                    data: raw.data(),
                })
            }
        }
    }

    /// Write an architecture-appropriate `struct epoll_event` to guest memory
    /// (16-byte aligned on `arm64`, 12-byte packed on `x86_64`).
    pub fn write_epoll_event(&self, guest_addr: u64, ev: EpollEvent) -> Result<(), Errno> {
        match self.arch() {
            ArchKind::Arm64 => {
                let raw = rvisor_kernel_abi::arm64::EpollEvent::new(ev.events, ev.data);
                self.copy_out(guest_addr, &raw.to_le_bytes())
            }
            ArchKind::X86_64 => {
                let raw = rvisor_kernel_abi::x86_64::EpollEvent::new(ev.events, ev.data);
                self.copy_out(guest_addr, &raw.to_le_bytes())
            }
        }
    }
}
