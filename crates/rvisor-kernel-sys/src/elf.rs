//! Multi-architecture ELF64 executable loader (`arm64` and `x86_64`) and initial
//! guest stack builder.
//!
//! Handles `ET_EXEC`, `ET_DYN` (PIE) and `PT_INTERP`: the interpreter is fetched through
//! an [`InterpResolver`], placed top-down in the mmap area, and the task starts at its
//! entry with the Linux auxiliary vector. Segment bytes come either from warden memory
//! ([`ElfImage::Bytes`], copied into fresh pages) or from an `rvisor-kernel-mm` file
//! ([`ElfImage::Content`], mapped `MAP_PRIVATE` so pages share and copy on write).
//! Every header field is untrusted and bounds-checked.

use core::fmt;
use std::sync::Arc;

use rvisor_kernel_abi::elf::{
    AT_BASE, AT_CLKTCK, AT_EGID, AT_ENTRY, AT_EUID, AT_FLAGS, AT_GID, AT_HWCAP, AT_HWCAP2,
    AT_PAGESZ, AT_PHDR, AT_PHENT, AT_PHNUM, AT_SECURE, AT_SYSINFO_EHDR, AT_UID, PF_R, PF_W, PF_X,
    PT_GNU_STACK, PT_INTERP,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED_NOREPLACE, MAP_PRIVATE};
use rvisor_kernel_arch::arm64::{Arm64, FpState as Arm64FpState, Regs as Arm64Regs};
use rvisor_kernel_arch::stack::{
    AT_RANDOM_SIZE, AuxvEntry, Elf64Ehdr, Elf64Phdr, ElfError, InitialStackImage, InitialStackSpec,
    ParsedElf64, StackError, build_initial_stack,
};
use rvisor_kernel_arch::x86_64::{FpState as X86_64FpState, Regs as X86_64Regs, X86_64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, FpStateLayout};
use rvisor_kernel_core::kind::{AddressSpace, FileContent, Task};
use rvisor_kernel_core::{GuestRange, Platform, Prot};
use rvisor_kernel_mm::{MappingKind, MmError, MmManager, VmaInfo, VmaOrigin, align_down, align_up};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::TaskTables;

use crate::arch_regs::{store_x86_64_regs, x86_64_to_task_general_regs};

/// Default initial guest main-thread stack size (2 MiB).
pub const DEFAULT_STACK_SIZE: u64 = 2 * 1024 * 1024;

/// Largest program header table accepted (Linux `load_elf_phdrs` limit).
pub const MAX_PHDR_TABLE_BYTES: usize = 64 * 1024;

/// Largest `PT_INTERP` path accepted, including its NUL (`PATH_MAX`).
pub const MAX_INTERP_PATH: u64 = 4096;

/// `AT_MINSIGSTKSZ` (not yet in `rvisor-kernel-abi`).
pub const AT_MINSIGSTKSZ: u64 = 51;

const ELIBBAD: Errno = Errno(80);

const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;

const DEFAULT_ARGV: &[&[u8]] = &[b"/bin/guest"];

const DEFAULT_RANDOM: [u8; AT_RANDOM_SIZE] = [
    0x31, 0x41, 0x59, 0x26, 0x53, 0x58, 0x97, 0x93, 0x23, 0x84, 0x62, 0x64, 0x33, 0x83, 0x27, 0x95,
];

/// Errors returned while loading an ELF64 executable into a guest address space.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ElfLoadError {
    /// ELF64 header or program header table validation failed.
    Elf(ElfError),
    /// Requested architecture does not match the platform/address-space architecture.
    ArchMismatch {
        expected: ArchKind,
        actual: ArchKind,
    },
    /// `PT_INTERP` passed to the static-only entry points ([`load_static_elf64`]).
    DynamicLinkerUnsupported,
    /// Executable contains no non-empty `PT_LOAD` segments.
    NoLoadSegments,
    /// Virtual address or size computation overflowed `u64` / `usize`.
    AddressOverflow,
    /// Entry point falls outside the Rule H2 `user_mappable` region.
    InvalidEntryPoint(u64),
    /// Fixed Rule H2 signal-return trampoline page is missing or has wrong protections.
    MissingTrampoline,
    /// Initial guest stack construction failed.
    Stack(StackError),
    /// Constructed initial stack image exceeds the configured stack mapping size.
    StackTooSmall,
    /// Underlying guest address-space mapping or copy-out error.
    Mm(MmError),
    /// `PT_LOAD` segments are out of order or share a page.
    OverlappingSegments,
    /// A `PT_LOAD` segment's `p_offset` and `p_vaddr` differ modulo the page size.
    MisalignedSegment,
    /// A `PT_LOAD` segment does not fit in the Rule H2 `user_mappable` region.
    SegmentOutOfRange,
    /// Program header table is larger than [`MAX_PHDR_TABLE_BYTES`].
    PhdrTableTooLarge,
    /// The image ended before a header or `PT_INTERP` path could be read.
    ShortRead,
    /// `PT_INTERP` is too short, too long, not NUL-terminated or empty.
    InvalidInterpPath,
    /// The [`InterpResolver`] could not open the interpreter.
    InterpOpen(Errno),
    /// The interpreter is not a valid ELF64 image for this architecture.
    InterpInvalid(ElfError),
    /// The interpreter itself has a `PT_INTERP`.
    InterpNested,
    /// [`ElfLoadSpec::vdso_base`] is not a page inside `vdso_reserved` past the trampoline.
    InvalidVdsoBase(u64),
}

impl ElfLoadError {
    /// The errno `execve(2)` reports for this error.
    pub const fn errno(self) -> Errno {
        match self {
            Self::Elf(_)
            | Self::ArchMismatch { .. }
            | Self::DynamicLinkerUnsupported
            | Self::NoLoadSegments
            | Self::AddressOverflow
            | Self::InvalidEntryPoint(_)
            | Self::OverlappingSegments
            | Self::MisalignedSegment
            | Self::PhdrTableTooLarge
            | Self::ShortRead
            | Self::InvalidInterpPath => Errno::ENOEXEC,
            Self::SegmentOutOfRange => Errno::ENOMEM,
            Self::InterpOpen(e) => e,
            Self::InterpInvalid(_) | Self::InterpNested => ELIBBAD,
            Self::Stack(StackError::StackOverflow) | Self::StackTooSmall => Errno::E2BIG,
            Self::Stack(_) | Self::MissingTrampoline | Self::InvalidVdsoBase(_) => Errno::EINVAL,
            Self::Mm(e) => e.to_errno(),
        }
    }
}

impl fmt::Display for ElfLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Elf(e) => write!(f, "invalid ELF64 image: {e}"),
            Self::ArchMismatch { expected, actual } => {
                write!(
                    f,
                    "ELF load architecture mismatch: expected {expected:?}, platform is {actual:?}"
                )
            }
            Self::DynamicLinkerUnsupported => {
                write!(
                    f,
                    "dynamically linked ELF (PT_INTERP) passed to the static loader"
                )
            }
            Self::NoLoadSegments => write!(f, "ELF64 image has no non-empty PT_LOAD segments"),
            Self::AddressOverflow => write!(f, "ELF64 virtual address or offset overflow"),
            Self::InvalidEntryPoint(addr) => {
                write!(
                    f,
                    "ELF64 entry point {addr:#x} lies outside user_mappable region"
                )
            }
            Self::MissingTrampoline => {
                write!(
                    f,
                    "Rule H2 signal-return trampoline page is missing or has invalid permissions"
                )
            }
            Self::Stack(e) => write!(f, "initial guest stack construction failed: {e}"),
            Self::StackTooSmall => {
                write!(f, "initial guest stack image exceeds mapped stack size")
            }
            Self::Mm(e) => write!(f, "address-space mapping failed during ELF load: {e}"),
            Self::OverlappingSegments => write!(f, "PT_LOAD segments overlap or are out of order"),
            Self::MisalignedSegment => {
                write!(
                    f,
                    "PT_LOAD p_offset and p_vaddr differ modulo the page size"
                )
            }
            Self::SegmentOutOfRange => write!(f, "PT_LOAD segment lies outside user_mappable"),
            Self::PhdrTableTooLarge => write!(f, "ELF64 program header table is too large"),
            Self::ShortRead => write!(f, "ELF64 image ended before its headers"),
            Self::InvalidInterpPath => write!(f, "invalid PT_INTERP path"),
            Self::InterpOpen(e) => write!(f, "cannot open ELF interpreter: errno {}", e.0),
            Self::InterpInvalid(e) => write!(f, "invalid ELF interpreter: {e}"),
            Self::InterpNested => write!(f, "ELF interpreter requests its own interpreter"),
            Self::InvalidVdsoBase(addr) => write!(f, "invalid vDSO base {addr:#x}"),
        }
    }
}

impl std::error::Error for ElfLoadError {}

impl From<ElfError> for ElfLoadError {
    fn from(err: ElfError) -> Self {
        Self::Elf(err)
    }
}

impl From<StackError> for ElfLoadError {
    fn from(err: StackError) -> Self {
        Self::Stack(err)
    }
}

impl From<MmError> for ElfLoadError {
    fn from(err: MmError) -> Self {
        Self::Mm(err)
    }
}

/// Configuration for loading an ELF64 binary into a guest address space.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ElfLoadSpec<'a> {
    /// Guest `argv` strings (`argv[0..argc]`).
    pub argv: &'a [&'a [u8]],
    /// Guest `envp` strings (`envp[0..envc]`).
    pub envp: &'a [&'a [u8]],
    /// Executable path emitted as `AT_EXECFN` (defaults to `argv[0]` when `None`).
    pub execfn: Option<&'a [u8]>,
    /// 16 random bytes placed on the initial stack for `AT_RANDOM`.
    pub random: [u8; AT_RANDOM_SIZE],
    /// Guest main-thread stack size in bytes (page-aligned up).
    pub stack_size: u64,
    /// Eagerly install copied `PT_LOAD` pages into the `Platform` backend (default `true`).
    pub eager_map: bool,
    /// Initial credential IDs placed in `auxv` (`AT_UID`/`AT_EUID`/`AT_GID`/`AT_EGID`).
    pub uid: u64,
    pub euid: u64,
    pub gid: u64,
    pub egid: u64,
    /// `AT_HWCAP` / `AT_HWCAP2` values.
    pub hwcap: u64,
    pub hwcap2: u64,
    /// Guest address of a vDSO the caller already mapped, emitted as `AT_SYSINFO_EHDR`.
    pub vdso_base: Option<u64>,
    /// Optional `/proc/<pid>/maps` [`VmaOrigin`] for the executable's `PT_LOAD` segments.
    pub exe_origin: Option<Arc<VmaOrigin>>,
}

impl Default for ElfLoadSpec<'static> {
    fn default() -> Self {
        ElfLoadSpec::new(DEFAULT_ARGV, &[])
    }
}

impl<'a> ElfLoadSpec<'a> {
    /// Create a load spec for the given `argv` and `envp` with default stack size and credentials.
    pub fn new(argv: &'a [&'a [u8]], envp: &'a [&'a [u8]]) -> Self {
        Self {
            argv,
            envp,
            execfn: argv.first().copied(),
            random: DEFAULT_RANDOM,
            stack_size: DEFAULT_STACK_SIZE,
            eager_map: true,
            uid: 0,
            euid: 0,
            gid: 0,
            egid: 0,
            hwcap: 0,
            hwcap2: 0,
            vdso_base: None,
            exe_origin: None,
        }
    }
}

/// Output of loading an ELF64 binary into a guest address space.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedElf {
    /// Target guest architecture of the loaded ELF64 image.
    pub arch: ArchKind,
    /// Where the task starts: the interpreter's entry if there is one, else [`Self::exe_entry`].
    pub entry_point: u64,
    /// Runtime entry of the executable itself (`AT_ENTRY`).
    pub exe_entry: u64,
    /// Load bias of the interpreter (`AT_BASE`), if the executable has `PT_INTERP`.
    pub interp_base: Option<u64>,
    /// Initial 16-byte-aligned guest stack pointer (`sp` / `rsp`).
    pub initial_sp: u64,
    /// Mapped guest stack virtual address range.
    pub stack_range: GuestRange,
    /// Initial page-aligned program break (`brk_start`).
    pub brk_start: u64,
    /// Segment relocation bias of the executable (`0` for `ET_EXEC`, PIE base for `ET_DYN`).
    pub load_bias: u64,
    /// Runtime virtual address of the executable's program header table (`AT_PHDR`), if mapped.
    pub phdr_vaddr: Option<u64>,
    /// Constructed initial guest stack image (copied into guest memory at `initial_sp`).
    pub stack_image: InitialStackImage,
    /// Initial guest CPU registers ready for `TaskTables::store_general_regs`
    /// (`arm64::Regs` directly on arm64, or encoded x86-64 `TaskGeneralRegs` on x86-64).
    pub initial_regs: Arm64Regs,
    /// Native x86-64 initial user registers when `arch == ArchKind::X86_64`.
    pub initial_x86_64_regs: Option<X86_64Regs>,
}

impl LoadedElf {
    /// The auxiliary vector placed on the initial stack, `AT_NULL` included, as
    /// `/proc/<pid>/auxv` serves it.
    pub fn auxv_bytes(&self) -> Vec<u8> {
        let null = AuxvEntry::new(0, 0);
        self.stack_image
            .auxv
            .iter()
            .chain([&null])
            .flat_map(|e| [e.key.to_le_bytes(), e.val.to_le_bytes()])
            .flatten()
            .collect()
    }

    /// Install the loaded image's initial general registers and architectural
    /// default FP/SIMD state into `owner`.
    pub fn install_into_task(&self, tasks: &TaskTables, owner: &mut PrivateOwner<Task>) {
        tasks.clear_fp_ext_state(owner);
        match self.arch {
            ArchKind::Arm64 => {
                tasks.store_regs(owner, self.initial_regs, Arm64FpState::default());
            }
            ArchKind::X86_64 => {
                let x86_regs = self
                    .initial_x86_64_regs
                    .unwrap_or_else(|| X86_64::init_user_regs(self.entry_point, self.initial_sp));
                store_x86_64_regs(tasks, owner, x86_regs, X86_64FpState::default_user());
            }
        }
    }
}

/// Where an ELF image's bytes live.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ElfImage<'a> {
    /// Bytes in warden memory; `PT_LOAD` pages are copied into fresh private pages.
    Bytes(&'a [u8]),
    /// An `rvisor-kernel-mm` file; `PT_LOAD` pages are mapped `MAP_PRIVATE` from it.
    Content(Handle<FileContent>),
}

/// Opens the `PT_INTERP` interpreter named by an executable.
pub trait InterpResolver {
    /// Return the interpreter at `path` (the `PT_INTERP` string without its NUL).
    fn open_interp(&mut self, path: &[u8]) -> Result<ElfImage<'_>, Errno>;

    /// Like [`Self::open_interp`], also returning `/proc/<pid>/maps` [`VmaOrigin`] metadata.
    fn open_interp_with_origin(
        &mut self,
        path: &[u8],
    ) -> Result<(ElfImage<'_>, Option<Arc<VmaOrigin>>), Errno> {
        Ok((self.open_interp(path)?, None))
    }
}

/// Resolver for callers without a filesystem: every interpreter is `ENOENT`.
#[derive(Copy, Clone, Debug, Default)]
pub struct NoInterp;

impl InterpResolver for NoInterp {
    fn open_interp(&mut self, _path: &[u8]) -> Result<ElfImage<'_>, Errno> {
        Err(Errno::ENOENT)
    }
}

/// Object-safe slice of [`MmManager`] the loader needs, so `execve` can load
/// through `&dyn GuestMm` (see `GuestMm::elf_mm`).
pub trait ElfMm {
    fn platform_arch(&self) -> ArchKind;
    fn fp_layout(&self) -> FpStateLayout;
    fn layout(&self) -> AddressSpaceLayout;
    fn lookup_vma(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
    ) -> Result<Option<VmaInfo>, MmError>;
    #[allow(clippy::too_many_arguments)]
    fn map_initial_segment(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        mem_len: u64,
        prot: Prot,
        init_offset: usize,
        init_bytes: &[u8],
        eager_map: bool,
    ) -> Result<GuestRange, MmError>;
    #[allow(clippy::too_many_arguments)]
    fn map_initial_segment_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        mem_len: u64,
        prot: Prot,
        init_offset: usize,
        init_bytes: &[u8],
        eager_map: bool,
        _file_offset: u64,
        _origin: Option<Arc<VmaOrigin>>,
    ) -> Result<GuestRange, MmError> {
        self.map_initial_segment(
            thread,
            as_handle,
            start,
            mem_len,
            prot,
            init_offset,
            init_bytes,
            eager_map,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn mmap_file(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
    ) -> Result<u64, MmError>;
    #[allow(clippy::too_many_arguments)]
    fn mmap_file_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
        _origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        self.mmap_file(
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags,
            file_content,
            file_offset,
        )
    }
    fn mmap_anonymous(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
    ) -> Result<u64, MmError>;
    fn munmap(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
    ) -> Result<(), MmError>;
    fn mprotect(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
    ) -> Result<(), MmError>;
    fn map_stack(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        stack_top: u64,
        size: u64,
    ) -> Result<GuestRange, MmError>;
    fn init_brk(&self, as_handle: Handle<AddressSpace>, brk_start: u64) -> Result<(), MmError>;
    fn copy_out(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        src: &[u8],
    ) -> Result<(), MmError>;
    fn zero_user(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        len: usize,
    ) -> Result<(), MmError>;
    fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, MmError>;
    fn file_content_size(&self, fc: Handle<FileContent>) -> Result<u64, MmError>;
}

impl<P: Platform> ElfMm for MmManager<P> {
    fn platform_arch(&self) -> ArchKind {
        self.platform().caps().arch
    }
    fn fp_layout(&self) -> FpStateLayout {
        self.platform().caps().fp_state
    }
    fn layout(&self) -> AddressSpaceLayout {
        MmManager::layout(self)
    }
    fn lookup_vma(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
    ) -> Result<Option<VmaInfo>, MmError> {
        MmManager::lookup_vma(self, as_handle, addr)
    }
    fn map_initial_segment(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        mem_len: u64,
        prot: Prot,
        init_offset: usize,
        init_bytes: &[u8],
        eager_map: bool,
    ) -> Result<GuestRange, MmError> {
        MmManager::map_initial_segment(
            self,
            thread,
            as_handle,
            start,
            mem_len,
            prot,
            init_offset,
            init_bytes,
            eager_map,
        )
    }
    fn map_initial_segment_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        mem_len: u64,
        prot: Prot,
        init_offset: usize,
        init_bytes: &[u8],
        eager_map: bool,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<GuestRange, MmError> {
        MmManager::map_initial_segment_with_origin(
            self,
            thread,
            as_handle,
            start,
            mem_len,
            prot,
            init_offset,
            init_bytes,
            eager_map,
            file_offset,
            origin,
        )
    }
    fn mmap_file(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
    ) -> Result<u64, MmError> {
        MmManager::mmap_file(
            self,
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags,
            file_content,
            file_offset,
        )
    }
    fn mmap_file_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        MmManager::mmap_file_ext_with_origin(
            self,
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags,
            file_content,
            file_offset,
            rvisor_kernel_mm::MappingFlags::default(),
            origin,
        )
    }
    fn mmap_anonymous(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
    ) -> Result<u64, MmError> {
        MmManager::mmap_anonymous(self, thread, as_handle, addr, len, prot, flags)
    }
    fn munmap(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
    ) -> Result<(), MmError> {
        MmManager::munmap(self, thread, as_handle, addr, len)
    }
    fn mprotect(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
    ) -> Result<(), MmError> {
        MmManager::mprotect(self, thread, as_handle, addr, len, prot)
    }
    fn map_stack(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        stack_top: u64,
        size: u64,
    ) -> Result<GuestRange, MmError> {
        MmManager::map_stack(self, thread, as_handle, stack_top, size)
    }
    fn init_brk(&self, as_handle: Handle<AddressSpace>, brk_start: u64) -> Result<(), MmError> {
        MmManager::init_brk(self, as_handle, brk_start)
    }
    fn copy_out(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        src: &[u8],
    ) -> Result<(), MmError> {
        MmManager::copy_out(self, as_handle, guest_addr, src)
    }
    fn zero_user(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        len: usize,
    ) -> Result<(), MmError> {
        MmManager::zero_user(self, as_handle, guest_addr, len)
    }
    fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, MmError> {
        MmManager::read_file(self, fc, offset, dst)
    }
    fn file_content_size(&self, fc: Handle<FileContent>) -> Result<u64, MmError> {
        MmManager::file_content_size(self, fc)
    }
}

/// Load a static ELF64 executable (`ET_EXEC` or static `ET_DYN` PIE) for the
/// platform's target architecture, rejecting `PT_INTERP`.
///
/// # Error Cleanup
/// Callers should pass a freshly created `AddressSpace` and destroy it via
/// `MmManager::destroy_address_space` if loading returns `Err(_)`: segments or
/// stack pages mapped before a later validation/mapping error remain in
/// `as_handle` until the address space is destroyed.
pub fn load_static_elf64<P: Platform>(
    mm: &MmManager<P>,
    thread: &RegisteredThread,
    as_handle: Handle<AddressSpace>,
    image: &[u8],
    spec: &ElfLoadSpec<'_>,
) -> Result<LoadedElf, ElfLoadError> {
    match mm.platform().caps().arch {
        ArchKind::Arm64 => {
            load_static_elf64_for_arch::<Arm64, P>(mm, thread, as_handle, image, spec)
        }
        ArchKind::X86_64 => {
            load_static_elf64_for_arch::<X86_64, P>(mm, thread, as_handle, image, spec)
        }
    }
}

/// Load a static ELF64 executable explicitly validated against target ISA `A`
/// (`Arm64` or `X86_64`) and its Rule H2 [`AddressSpaceLayout`].
pub fn load_static_elf64_for_arch<A: Arch, P: Platform>(
    mm: &MmManager<P>,
    thread: &RegisteredThread,
    as_handle: Handle<AddressSpace>,
    image: &[u8],
    spec: &ElfLoadSpec<'_>,
) -> Result<LoadedElf, ElfLoadError> {
    load_inner::<A>(mm, thread, as_handle, ElfImage::Bytes(image), None, spec)
}

/// Load an ELF64 executable (static, PIE or dynamically linked) for the platform's
/// architecture. A `PT_INTERP` is opened through `interp` and loaded too; the task
/// then starts in the interpreter. Same error cleanup contract as [`load_static_elf64`].
pub fn load_elf64(
    mm: &dyn ElfMm,
    thread: &RegisteredThread,
    as_handle: Handle<AddressSpace>,
    image: ElfImage<'_>,
    interp: &mut dyn InterpResolver,
    spec: &ElfLoadSpec<'_>,
) -> Result<LoadedElf, ElfLoadError> {
    match mm.platform_arch() {
        ArchKind::Arm64 => load_inner::<Arm64>(mm, thread, as_handle, image, Some(interp), spec),
        ArchKind::X86_64 => load_inner::<X86_64>(mm, thread, as_handle, image, Some(interp), spec),
    }
}

/// [`load_elf64`] validated against target ISA `A`.
pub fn load_elf64_for_arch<A: Arch>(
    mm: &dyn ElfMm,
    thread: &RegisteredThread,
    as_handle: Handle<AddressSpace>,
    image: ElfImage<'_>,
    interp: &mut dyn InterpResolver,
    spec: &ElfLoadSpec<'_>,
) -> Result<LoadedElf, ElfLoadError> {
    load_inner::<A>(mm, thread, as_handle, image, Some(interp), spec)
}

fn load_inner<A: Arch>(
    mm: &dyn ElfMm,
    thread: &RegisteredThread,
    as_handle: Handle<AddressSpace>,
    image: ElfImage<'_>,
    interp: Option<&mut dyn InterpResolver>,
    spec: &ElfLoadSpec<'_>,
) -> Result<LoadedElf, ElfLoadError> {
    let platform_arch = mm.platform_arch();
    if platform_arch != A::KIND {
        return Err(ElfLoadError::ArchMismatch {
            expected: A::KIND,
            actual: platform_arch,
        });
    }
    let layout = mm.layout();

    let exe = ElfFile::open::<A>(mm, image)?;
    if interp.is_none() && exe.has(PT_INTERP) {
        return Err(ElfLoadError::DynamicLinkerUnsupported);
    }
    let interp_path = exe.interp_path(mm)?;
    check_trampoline::<A>(mm, as_handle, &layout)?;
    if let Some(base) = spec.vdso_base {
        check_vdso_base(&layout, base)?;
    }

    let exe_segs = exe.load_segments(layout.page_size)?;
    let load_bias = if exe.parsed.ehdr.is_pie() {
        layout
            .default_pie_base
            .checked_sub(align_down(exe_segs[0].p_vaddr, layout.page_size))
            .ok_or(ElfLoadError::AddressOverflow)?
    } else {
        0
    };
    let exe_origin = spec.exe_origin.clone().or_else(|| {
        spec.execfn
            .and_then(|p| core::str::from_utf8(p).ok())
            .filter(|p| !p.is_empty())
            .map(|p| Arc::new(VmaOrigin::path_only(p)))
    });
    let brk_start = exe.map_segments(
        mm,
        thread,
        as_handle,
        &exe_segs,
        load_bias,
        spec,
        exe_origin.as_ref(),
    )?;
    mm.init_brk(as_handle, brk_start)?;
    let exe_entry = checked_entry(&layout, load_bias, exe.parsed.ehdr.e_entry)?;

    let mut interp_base = None;
    let mut entry_point = exe_entry;
    if let (Some(path), Some(resolver)) = (interp_path, interp) {
        let (img, interp_origin) = resolver
            .open_interp_with_origin(&path)
            .map_err(ElfLoadError::InterpOpen)?;
        let interp_origin = interp_origin.or_else(|| {
            core::str::from_utf8(&path)
                .ok()
                .filter(|p| !p.is_empty())
                .map(|p| Arc::new(VmaOrigin::path_only(p)))
        });
        let ld = ElfFile::open::<A>(mm, img).map_err(|e| match e {
            ElfLoadError::Elf(e) => ElfLoadError::InterpInvalid(e),
            other => other,
        })?;
        if ld.has(PT_INTERP) {
            return Err(ElfLoadError::InterpNested);
        }
        let segs = ld.load_segments(layout.page_size)?;
        let bias = if ld.parsed.ehdr.is_pie() {
            reserve_span(mm, thread, as_handle, &segs, layout.page_size)?
        } else {
            0
        };
        ld.map_segments(
            mm,
            thread,
            as_handle,
            &segs,
            bias,
            spec,
            interp_origin.as_ref(),
        )?;
        entry_point = checked_entry(&layout, bias, ld.parsed.ehdr.e_entry)?;
        interp_base = Some(bias);
    }

    let stack_range = mm.map_stack(thread, as_handle, layout.default_stack_top, spec.stack_size)?;
    let exec_stack = exe
        .parsed
        .phdrs
        .iter()
        .find(|p| p.p_type == PT_GNU_STACK)
        .is_some_and(|p| p.p_flags & PF_X != 0);
    if exec_stack {
        mm.mprotect(
            thread,
            as_handle,
            stack_range.start,
            stack_range.len,
            Prot::READ.union(Prot::WRITE).union(Prot::EXEC),
        )?;
    }

    let phdr_vaddr = exe.parsed.phdr_vaddr(load_bias);
    let mut auxv = Vec::with_capacity(20);
    if let Some(base) = spec.vdso_base {
        auxv.push(AuxvEntry::new(AT_SYSINFO_EHDR, base));
    }
    auxv.push(AuxvEntry::new(
        AT_MINSIGSTKSZ,
        min_sigstksz(A::KIND, mm.fp_layout()),
    ));
    auxv.push(AuxvEntry::new(AT_HWCAP, spec.hwcap));
    auxv.push(AuxvEntry::new(AT_PAGESZ, layout.page_size));
    auxv.push(AuxvEntry::new(AT_CLKTCK, 100));
    if let Some(phdr_va) = phdr_vaddr {
        auxv.push(AuxvEntry::new(AT_PHDR, phdr_va));
    }
    auxv.push(AuxvEntry::new(
        AT_PHENT,
        u64::from(exe.parsed.ehdr.e_phentsize),
    ));
    auxv.push(AuxvEntry::new(AT_PHNUM, u64::from(exe.parsed.ehdr.e_phnum)));
    auxv.push(AuxvEntry::new(AT_BASE, interp_base.unwrap_or(0)));
    auxv.push(AuxvEntry::new(AT_FLAGS, 0));
    auxv.push(AuxvEntry::new(AT_ENTRY, exe_entry));
    auxv.push(AuxvEntry::new(AT_UID, spec.uid));
    auxv.push(AuxvEntry::new(AT_EUID, spec.euid));
    auxv.push(AuxvEntry::new(AT_GID, spec.gid));
    auxv.push(AuxvEntry::new(AT_EGID, spec.egid));
    auxv.push(AuxvEntry::new(AT_SECURE, 0));
    auxv.push(AuxvEntry::new(AT_HWCAP2, spec.hwcap2));

    let execfn = spec.execfn.or_else(|| spec.argv.first().copied());
    let stack_image = build_initial_stack::<A>(&InitialStackSpec {
        stack_top: layout.default_stack_top,
        argv: spec.argv,
        envp: spec.envp,
        execfn,
        random: spec.random,
        auxv: &auxv,
    })?;
    if stack_image.sp < stack_range.start {
        return Err(ElfLoadError::StackTooSmall);
    }
    mm.copy_out(as_handle, stack_image.sp, &stack_image.bytes)?;

    let initial_sp = stack_image.sp;
    let (initial_regs, initial_x86_64_regs) = match A::KIND {
        ArchKind::Arm64 => (Arm64::init_user_regs(entry_point, initial_sp), None),
        ArchKind::X86_64 => {
            let x86 = X86_64::init_user_regs(entry_point, initial_sp);
            (x86_64_to_task_general_regs(x86).to_arch(), Some(x86))
        }
    };

    Ok(LoadedElf {
        arch: A::KIND,
        entry_point,
        exe_entry,
        interp_base,
        initial_sp,
        stack_range,
        brk_start,
        load_bias,
        phdr_vaddr,
        stack_image,
        initial_regs,
        initial_x86_64_regs,
    })
}

/// An opened ELF image with validated headers.
struct ElfFile<'a> {
    image: ElfImage<'a>,
    size: u64,
    parsed: ParsedElf64,
}

impl<'a> ElfFile<'a> {
    fn open<A: Arch>(mm: &dyn ElfMm, image: ElfImage<'a>) -> Result<Self, ElfLoadError> {
        let size = match image {
            ElfImage::Bytes(b) => b.len() as u64,
            ElfImage::Content(fc) => mm.file_content_size(fc)?,
        };
        let size_usize = usize::try_from(size).map_err(|_| ElfLoadError::AddressOverflow)?;

        let mut eh = [0u8; ELF64_EHDR_SIZE];
        let eh_len = size_usize.min(ELF64_EHDR_SIZE);
        read_exact(mm, image, size, 0, &mut eh[..eh_len])?;
        let ehdr = Elf64Ehdr::parse_and_validate::<A>(&eh[..eh_len])?;
        let table = ehdr.validate_phdr_bounds(size_usize)?;
        if table.len() > MAX_PHDR_TABLE_BYTES {
            return Err(ElfLoadError::PhdrTableTooLarge);
        }
        let mut raw = vec![0u8; table.len()];
        read_exact(mm, image, size, table.start as u64, &mut raw)?;
        let mut phdrs = Vec::with_capacity(usize::from(ehdr.e_phnum));
        for (index, chunk) in raw.as_chunks::<ELF64_PHDR_SIZE>().0.iter().enumerate() {
            let phdr = Elf64Phdr::parse(chunk)?;
            phdr.validate_in_image(index, size_usize)?;
            phdrs.push(phdr);
        }
        Ok(Self {
            image,
            size,
            parsed: ParsedElf64 { ehdr, phdrs },
        })
    }

    fn read_exact(&self, mm: &dyn ElfMm, offset: u64, dst: &mut [u8]) -> Result<(), ElfLoadError> {
        read_exact(mm, self.image, self.size, offset, dst)
    }

    fn has(&self, p_type: u32) -> bool {
        self.parsed.phdrs.iter().any(|p| p.p_type == p_type)
    }

    /// The first `PT_INTERP` path, without its NUL.
    fn interp_path(&self, mm: &dyn ElfMm) -> Result<Option<Vec<u8>>, ElfLoadError> {
        let Some(ph) = self.parsed.phdrs.iter().find(|p| p.p_type == PT_INTERP) else {
            return Ok(None);
        };
        if ph.p_filesz < 2 || ph.p_filesz > MAX_INTERP_PATH {
            return Err(ElfLoadError::InvalidInterpPath);
        }
        let mut path = vec![0u8; ph.p_filesz as usize];
        self.read_exact(mm, ph.p_offset, &mut path)?;
        if path.last() != Some(&0) {
            return Err(ElfLoadError::InvalidInterpPath);
        }
        let len = path.iter().position(|&b| b == 0).unwrap_or(0);
        if len == 0 {
            return Err(ElfLoadError::InvalidInterpPath);
        }
        path.truncate(len);
        Ok(Some(path))
    }

    /// Non-empty `PT_LOAD`s, ascending, page-disjoint and page-congruent.
    fn load_segments(&self, page: u64) -> Result<Vec<Elf64Phdr>, ElfLoadError> {
        let segs: Vec<Elf64Phdr> = self
            .parsed
            .phdrs
            .iter()
            .copied()
            .filter(|p| p.is_load() && p.p_memsz > 0)
            .collect();
        if segs.is_empty() {
            return Err(ElfLoadError::NoLoadSegments);
        }
        let mut prev_end = None;
        for s in &segs {
            if s.p_vaddr % page != s.p_offset % page {
                return Err(ElfLoadError::MisalignedSegment);
            }
            let end = s
                .p_vaddr
                .checked_add(s.p_memsz)
                .and_then(|e| align_up(e, page))
                .ok_or(ElfLoadError::AddressOverflow)?;
            if prev_end.is_some_and(|p| align_down(s.p_vaddr, page) < p) {
                return Err(ElfLoadError::OverlappingSegments);
            }
            prev_end = Some(end);
        }
        Ok(segs)
    }

    /// Map `segs` at `bias`; returns the page-aligned end of the highest segment.
    #[allow(clippy::too_many_arguments)]
    fn map_segments(
        &self,
        mm: &dyn ElfMm,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        segs: &[Elf64Phdr],
        bias: u64,
        spec: &ElfLoadSpec<'_>,
        origin: Option<&Arc<VmaOrigin>>,
    ) -> Result<u64, ElfLoadError> {
        let layout = mm.layout();
        let page = layout.page_size;
        let mut max_end = 0;
        for seg in segs {
            let vaddr = bias
                .checked_add(seg.p_vaddr)
                .ok_or(ElfLoadError::AddressOverflow)?;
            let mem_end = vaddr
                .checked_add(seg.p_memsz)
                .and_then(|e| align_up(e, page))
                .ok_or(ElfLoadError::AddressOverflow)?;
            let page_start = align_down(vaddr, page);
            if !layout.is_user_mappable(page_start, mem_end - page_start) {
                return Err(ElfLoadError::SegmentOutOfRange);
            }
            let file_end = vaddr + seg.p_filesz;
            let file_pages_end = if seg.p_filesz > 0 {
                align_up(file_end, page).ok_or(ElfLoadError::AddressOverflow)?
            } else {
                page_start
            };
            let file_off = seg.p_offset - (vaddr - page_start);
            let prot = elf_flags_to_prot(seg.p_flags);

            if file_pages_end > page_start {
                let len = file_pages_end - page_start;
                match self.image {
                    ElfImage::Bytes(b) => {
                        let bytes = &b[file_off as usize..(seg.p_offset + seg.p_filesz) as usize];
                        mm.map_initial_segment_with_origin(
                            thread,
                            as_handle,
                            page_start,
                            len,
                            prot,
                            0,
                            bytes,
                            spec.eager_map,
                            file_off,
                            origin.cloned(),
                        )?;
                    }
                    ElfImage::Content(fc) => {
                        let zero = seg.p_memsz > seg.p_filesz && file_end < file_pages_end;
                        let map_prot = if zero { prot.union(Prot::WRITE) } else { prot };
                        mm.mmap_file_with_origin(
                            thread,
                            as_handle,
                            page_start,
                            len,
                            map_prot,
                            MAP_PRIVATE | MAP_FIXED_NOREPLACE,
                            fc,
                            file_off,
                            origin.cloned(),
                        )?;
                        if zero {
                            mm.zero_user(
                                as_handle,
                                file_end,
                                (file_pages_end - file_end) as usize,
                            )?;
                        }
                        if map_prot != prot {
                            mm.mprotect(thread, as_handle, page_start, len, prot)?;
                        }
                    }
                }
            }
            if mem_end > file_pages_end {
                mm.mmap_anonymous(
                    thread,
                    as_handle,
                    file_pages_end,
                    mem_end - file_pages_end,
                    prot,
                    MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                )?;
            }
            max_end = max_end.max(mem_end);
        }
        Ok(max_end)
    }
}

fn read_exact(
    mm: &dyn ElfMm,
    image: ElfImage<'_>,
    size: u64,
    offset: u64,
    dst: &mut [u8],
) -> Result<(), ElfLoadError> {
    let end = offset
        .checked_add(dst.len() as u64)
        .ok_or(ElfLoadError::ShortRead)?;
    if end > size {
        return Err(ElfLoadError::ShortRead);
    }
    match image {
        ElfImage::Bytes(b) => {
            let start = offset as usize;
            dst.copy_from_slice(&b[start..start + dst.len()]);
        }
        ElfImage::Content(fc) => {
            let mut done = 0usize;
            while done < dst.len() {
                let n = mm.read_file(fc, offset + done as u64, &mut dst[done..])?;
                if n == 0 {
                    return Err(ElfLoadError::ShortRead);
                }
                done += n;
            }
        }
    }
    Ok(())
}

/// Pick a top-down mmap-area base for an `ET_DYN` interpreter; returns its load bias.
fn reserve_span(
    mm: &dyn ElfMm,
    thread: &RegisteredThread,
    as_handle: Handle<AddressSpace>,
    segs: &[Elf64Phdr],
    page: u64,
) -> Result<u64, ElfLoadError> {
    let first = align_down(segs[0].p_vaddr, page);
    let last = segs[segs.len() - 1];
    let end = align_up(last.p_vaddr + last.p_memsz, page).ok_or(ElfLoadError::AddressOverflow)?;
    let span = end - first;
    let base = mm.mmap_anonymous(
        thread,
        as_handle,
        0,
        span,
        Prot::NONE,
        MAP_PRIVATE | MAP_ANONYMOUS,
    )?;
    mm.munmap(thread, as_handle, base, span)?;
    base.checked_sub(first).ok_or(ElfLoadError::AddressOverflow)
}

fn checked_entry(
    layout: &AddressSpaceLayout,
    bias: u64,
    e_entry: u64,
) -> Result<u64, ElfLoadError> {
    let entry = bias
        .checked_add(e_entry)
        .ok_or(ElfLoadError::AddressOverflow)?;
    if !layout.user_mappable.contains(entry) {
        return Err(ElfLoadError::InvalidEntryPoint(entry));
    }
    Ok(entry)
}

/// Verify the fixed Rule H2 signal-return trampoline page matches `A::LAYOUT` and is mapped RX.
fn check_trampoline<A: Arch>(
    mm: &dyn ElfMm,
    as_handle: Handle<AddressSpace>,
    layout: &AddressSpaceLayout,
) -> Result<(), ElfLoadError> {
    if layout.sigreturn_trampoline_page != A::LAYOUT.sigreturn_trampoline_page
        || layout.sigreturn_trampoline_addr != A::LAYOUT.sigreturn_trampoline_addr
        || layout.guest_max_addr != A::LAYOUT.guest_max_addr
    {
        return Err(ElfLoadError::MissingTrampoline);
    }
    let vma = mm
        .lookup_vma(as_handle, layout.sigreturn_trampoline_page)?
        .ok_or(ElfLoadError::MissingTrampoline)?;
    if vma.kind != MappingKind::Trampoline
        || vma.prot != Prot::READ.union(Prot::EXEC)
        || vma.start != layout.sigreturn_trampoline_page
        || vma.end < layout.sigreturn_trampoline_page + layout.page_size
    {
        return Err(ElfLoadError::MissingTrampoline);
    }
    Ok(())
}

fn check_vdso_base(layout: &AddressSpaceLayout, base: u64) -> Result<(), ElfLoadError> {
    let ok = base.is_multiple_of(layout.page_size)
        && layout.vdso_reserved.contains(base)
        && base != layout.sigreturn_trampoline_page;
    if ok {
        Ok(())
    } else {
        Err(ElfLoadError::InvalidVdsoBase(base))
    }
}

/// Smallest signal stack that fits the frame rvisor delivers (`AT_MINSIGSTKSZ`) on a
/// platform whose FP state has layout `fp`, never below the architecture's legacy
/// `MINSIGSTKSZ` (2048 on x86-64, 5120 on arm64).
pub const fn min_sigstksz(arch: ArchKind, fp: FpStateLayout) -> u64 {
    let (frame, legacy) = match arch {
        ArchKind::Arm64 => (
            rvisor_kernel_arch::arm64::signal::RT_SIGFRAME_SIZE as u64 + 16,
            5120,
        ),
        ArchKind::X86_64 => {
            use rvisor_kernel_arch::x86_64::{rt_sigframe_max_size, sigframe_xstate_size};
            (rt_sigframe_max_size(sigframe_xstate_size(fp)), 2048)
        }
    };
    if frame > legacy { frame } else { legacy }
}

/// Convert ELF64 `PF_*` segment permission flags into kernel [`Prot`].
#[inline]
pub const fn elf_flags_to_prot(p_flags: u32) -> Prot {
    let mut bits = 0u8;
    if (p_flags & PF_R) != 0 {
        bits |= Prot::READ.0;
    }
    if (p_flags & PF_W) != 0 {
        bits |= Prot::WRITE.0;
    }
    if (p_flags & PF_X) != 0 {
        bits |= Prot::EXEC.0;
    }
    Prot(bits)
}
