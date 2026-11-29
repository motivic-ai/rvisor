//! Multi-architecture static ELF64 executable loader (`arm64` and `x86_64`)
//! and initial guest stack builder.
//!
//! Uses `rvisor-kernel-arch` (`parse_elf64`, `build_initial_stack`) and
//! `rvisor-kernel-mm` (`map_initial_segment`, `init_brk`, `map_stack`,
//! `copy_out`) to map `ET_EXEC` and static `ET_DYN` (PIE) binaries into a
//! guest address space while verifying the fixed Rule H2 signal-return
//! trampoline page for the target architecture.

use core::fmt;

use rvisor_kernel_abi::elf::{
    AT_CLKTCK, AT_EGID, AT_ENTRY, AT_EUID, AT_GID, AT_HWCAP, AT_PAGESZ, AT_PHDR, AT_PHENT,
    AT_PHNUM, AT_SECURE, AT_SYSINFO_EHDR, AT_UID, PF_R, PF_W, PF_X, PT_INTERP,
};
use rvisor_kernel_arch::arm64::{Arm64, FpState as Arm64FpState, Regs as Arm64Regs};
use rvisor_kernel_arch::stack::{
    AT_RANDOM_SIZE, AuxvEntry, ElfError, InitialStackImage, InitialStackSpec, StackError,
    build_initial_stack, parse_elf64,
};
use rvisor_kernel_arch::x86_64::{FpState as X86_64FpState, Regs as X86_64Regs, X86_64};
use rvisor_kernel_arch::{Arch, ArchKind};
use rvisor_kernel_core::kind::{AddressSpace, Task};
use rvisor_kernel_core::{GuestRange, Platform, Prot};
use rvisor_kernel_mm::{MappingKind, MmError, MmManager, align_down, align_up};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::TaskTables;

use crate::arch_regs::{store_x86_64_regs, x86_64_to_task_general_regs};

/// Default initial guest main-thread stack size (2 MiB).
pub const DEFAULT_STACK_SIZE: u64 = 2 * 1024 * 1024;

/// Default fallback `argv` when callers use [`ElfLoadSpec::default`].
const DEFAULT_ARGV: &[&[u8]] = &[b"/bin/guest"];

/// Errors returned while loading a static ELF64 executable into a guest address space.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ElfLoadError {
    /// ELF64 header or program header table validation failed.
    Elf(ElfError),
    /// Requested architecture does not match the platform/address-space architecture.
    ArchMismatch {
        expected: ArchKind,
        actual: ArchKind,
    },
    /// Executable requires a dynamic linker (`PT_INTERP`), unsupported in G1.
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
                write!(f, "dynamically linked ELF (PT_INTERP) is unsupported in G1")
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

/// Configuration for loading a static ELF64 binary into a guest address space.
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
    /// Eagerly map `PT_LOAD` segments into the `Platform` backend (default `true`).
    pub eager_map: bool,
    /// Initial credential IDs placed in `auxv` (`AT_UID`/`AT_EUID`/`AT_GID`/`AT_EGID`).
    pub uid: u64,
    pub euid: u64,
    pub gid: u64,
    pub egid: u64,
}

impl Default for ElfLoadSpec<'static> {
    fn default() -> Self {
        Self {
            argv: DEFAULT_ARGV,
            envp: &[],
            execfn: Some(DEFAULT_ARGV[0]),
            random: [
                0x31, 0x41, 0x59, 0x26, 0x53, 0x58, 0x97, 0x93, 0x23, 0x84, 0x62, 0x64, 0x33, 0x83,
                0x27, 0x95,
            ],
            stack_size: DEFAULT_STACK_SIZE,
            eager_map: true,
            uid: 0,
            euid: 0,
            gid: 0,
            egid: 0,
        }
    }
}

impl<'a> ElfLoadSpec<'a> {
    /// Create a load spec for the given `argv` and `envp` with default stack size and credentials.
    pub fn new(argv: &'a [&'a [u8]], envp: &'a [&'a [u8]]) -> Self {
        let execfn = argv.first().copied();
        Self {
            argv,
            envp,
            execfn,
            random: [
                0x31, 0x41, 0x59, 0x26, 0x53, 0x58, 0x97, 0x93, 0x23, 0x84, 0x62, 0x64, 0x33, 0x83,
                0x27, 0x95,
            ],
            stack_size: DEFAULT_STACK_SIZE,
            eager_map: true,
            uid: 0,
            euid: 0,
            gid: 0,
            egid: 0,
        }
    }
}

/// Output of loading a static ELF64 binary into a guest address space.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedElf {
    /// Target guest architecture of the loaded ELF64 image.
    pub arch: ArchKind,
    /// Runtime entry point virtual address (`e_entry + load_bias`).
    pub entry_point: u64,
    /// Initial 16-byte-aligned guest stack pointer (`sp` / `rsp`).
    pub initial_sp: u64,
    /// Mapped guest stack virtual address range.
    pub stack_range: GuestRange,
    /// Initial page-aligned program break (`brk_start`).
    pub brk_start: u64,
    /// Segment relocation bias (`0` for `ET_EXEC`, PIE base for `ET_DYN`).
    pub load_bias: u64,
    /// Runtime virtual address of the ELF program header table (`AT_PHDR`), if mapped.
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
    /// Install the loaded image's initial general registers and architectural
    /// default FP/SIMD state into `owner`.
    pub fn install_into_task(&self, tasks: &TaskTables, owner: &mut PrivateOwner<Task>) {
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

/// Load a static ELF64 executable (`ET_EXEC` or static `ET_DYN` PIE) for the
/// platform's target architecture (`ArchKind::Arm64` or `ArchKind::X86_64`),
/// mapping all `PT_LOAD` segments with zero-filled BSS, initializing `brk`,
/// mapping and populating the 16-byte-aligned initial stack (`argc`, `argv`,
/// `envp`, `auxv` with `AT_PLATFORM`), and verifying the fixed Rule H2
/// signal-return trampoline page.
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
/// (`Arm64` or `X86_64`) and its Rule H2 [`AddressSpaceLayout`](rvisor_kernel_arch::AddressSpaceLayout).
pub fn load_static_elf64_for_arch<A: Arch, P: Platform>(
    mm: &MmManager<P>,
    thread: &RegisteredThread,
    as_handle: Handle<AddressSpace>,
    image: &[u8],
    spec: &ElfLoadSpec<'_>,
) -> Result<LoadedElf, ElfLoadError> {
    let platform_arch = mm.platform().caps().arch;
    if platform_arch != A::KIND {
        return Err(ElfLoadError::ArchMismatch {
            expected: A::KIND,
            actual: platform_arch,
        });
    }

    let layout = mm.layout();
    let page_size = layout.page_size;

    // 1. Parse and validate ELF64 header and program headers for `A`.
    let parsed = parse_elf64::<A>(image)?;

    if parsed.phdrs.iter().any(|p| p.p_type == PT_INTERP) {
        return Err(ElfLoadError::DynamicLinkerUnsupported);
    }

    // 2. Verify the fixed Rule H2 signal-return trampoline page matches `A::LAYOUT`
    //    and is already mapped RX.
    if layout.sigreturn_trampoline_page != A::LAYOUT.sigreturn_trampoline_page
        || layout.sigreturn_trampoline_addr != A::LAYOUT.sigreturn_trampoline_addr
        || layout.guest_max_addr != A::LAYOUT.guest_max_addr
    {
        return Err(ElfLoadError::MissingTrampoline);
    }
    let tramp_vma = mm
        .lookup_vma(as_handle, layout.sigreturn_trampoline_page)?
        .ok_or(ElfLoadError::MissingTrampoline)?;
    if tramp_vma.kind != MappingKind::Trampoline
        || tramp_vma.prot != Prot::READ.union(Prot::EXEC)
        || tramp_vma.start != layout.sigreturn_trampoline_page
        || tramp_vma.end < layout.sigreturn_trampoline_page + page_size
    {
        return Err(ElfLoadError::MissingTrampoline);
    }

    // 3. Collect non-empty PT_LOAD segments and compute load_bias (0 for ET_EXEC, PIE base for ET_DYN).
    let load_segs: Vec<_> = parsed
        .phdrs
        .iter()
        .copied()
        .filter(|p| p.is_load() && p.p_memsz > 0)
        .collect();
    if load_segs.is_empty() {
        return Err(ElfLoadError::NoLoadSegments);
    }

    let load_bias = if parsed.ehdr.is_pie() {
        let min_vaddr = load_segs.iter().map(|p| p.p_vaddr).min().unwrap_or(0);
        let aligned_min = align_down(min_vaddr, page_size);
        layout
            .default_pie_base
            .checked_sub(aligned_min)
            .ok_or(ElfLoadError::AddressOverflow)?
    } else {
        0u64
    };

    // 4. Map every PT_LOAD segment with exact PF_R/PF_W/PF_X permissions and zero-filled BSS.
    let mut max_load_end = 0u64;
    for seg in &load_segs {
        let vaddr = load_bias
            .checked_add(seg.p_vaddr)
            .ok_or(ElfLoadError::AddressOverflow)?;
        let seg_end = vaddr
            .checked_add(seg.p_memsz)
            .ok_or(ElfLoadError::AddressOverflow)?;
        let page_start = align_down(vaddr, page_size);
        let page_end = align_up(seg_end, page_size).ok_or(ElfLoadError::AddressOverflow)?;
        let page_len = page_end - page_start;
        let init_offset =
            usize::try_from(vaddr - page_start).map_err(|_| ElfLoadError::AddressOverflow)?;

        let file_start =
            usize::try_from(seg.p_offset).map_err(|_| ElfLoadError::AddressOverflow)?;
        let file_len = usize::try_from(seg.p_filesz).map_err(|_| ElfLoadError::AddressOverflow)?;
        let file_end = file_start
            .checked_add(file_len)
            .ok_or(ElfLoadError::AddressOverflow)?;
        let file_slice = image
            .get(file_start..file_end)
            .ok_or(ElfLoadError::AddressOverflow)?;

        let prot = elf_flags_to_prot(seg.p_flags);
        mm.map_initial_segment(
            thread,
            as_handle,
            page_start,
            page_len,
            prot,
            init_offset,
            file_slice,
            spec.eager_map,
        )?;

        if page_end > max_load_end {
            max_load_end = page_end;
        }
    }

    // 5. Initialize program break (`brk_start`) right above the highest mapped PT_LOAD page.
    let brk_start = max_load_end;
    mm.init_brk(as_handle, brk_start)?;

    // 6. Validate runtime entry point lies within user_mappable.
    let entry_point = load_bias
        .checked_add(parsed.ehdr.e_entry)
        .ok_or(ElfLoadError::AddressOverflow)?;
    if !layout.user_mappable.contains(entry_point) {
        return Err(ElfLoadError::InvalidEntryPoint(entry_point));
    }

    // 7. Map initial guest stack and write 16-byte-aligned argc/argv/envp/auxv image via copy_out.
    let stack_range = mm.map_stack(thread, as_handle, layout.default_stack_top, spec.stack_size)?;
    let phdr_vaddr = parsed.phdr_vaddr(load_bias);

    let mut auxv = Vec::with_capacity(14);
    if let Some(phdr_va) = phdr_vaddr {
        auxv.push(AuxvEntry::new(AT_PHDR, phdr_va));
    }
    auxv.push(AuxvEntry::new(AT_PHENT, u64::from(parsed.ehdr.e_phentsize)));
    auxv.push(AuxvEntry::new(AT_PHNUM, u64::from(parsed.ehdr.e_phnum)));
    auxv.push(AuxvEntry::new(AT_PAGESZ, page_size));
    auxv.push(AuxvEntry::new(AT_ENTRY, entry_point));
    auxv.push(AuxvEntry::new(AT_UID, spec.uid));
    auxv.push(AuxvEntry::new(AT_EUID, spec.euid));
    auxv.push(AuxvEntry::new(AT_GID, spec.gid));
    auxv.push(AuxvEntry::new(AT_EGID, spec.egid));
    auxv.push(AuxvEntry::new(AT_SECURE, 0));
    auxv.push(AuxvEntry::new(AT_CLKTCK, 100));
    auxv.push(AuxvEntry::new(AT_HWCAP, 0));
    if let Some(vdso) = mm.vdso_base() {
        auxv.push(AuxvEntry::new(AT_SYSINFO_EHDR, vdso));
    }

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
