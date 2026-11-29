//! Shared ELF64 header/program-header validator and 16-byte-aligned initial
//! guest stack builder (`argc`, `argv`, `envp`, `auxv`), generic over [`Arch`].

use core::fmt;

use rvisor_kernel_abi::elf::{
    AT_BASE, AT_CLKTCK, AT_EGID, AT_ENTRY, AT_EUID, AT_EXECFN, AT_FLAGS, AT_GID, AT_NULL,
    AT_PAGESZ, AT_PHDR, AT_PHENT, AT_PHNUM, AT_PLATFORM, AT_RANDOM, AT_SECURE, AT_UID, ELF_MAGIC,
    ELFCLASS64, ELFDATA2LSB, ET_DYN, ET_EXEC, EV_CURRENT, PT_LOAD,
};

use crate::Arch;

/// Errors returned while validating an ELF64 image or program headers.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ElfError {
    /// Input buffer is too short for the ELF64 header or program header table.
    Truncated,
    /// Leading 4 bytes are not `\x7fELF`.
    BadMagic,
    /// `e_ident[EI_CLASS]` is not `ELFCLASS64`.
    NotElf64,
    /// `e_ident[EI_DATA]` is not `ELFDATA2LSB`.
    NotLittleEndian,
    /// ELF version is not `EV_CURRENT`.
    BadVersion,
    /// `e_type` is neither `ET_EXEC` nor `ET_DYN`.
    UnsupportedType(u16),
    /// `e_machine` does not match the target architecture's `Arch::ELF_MACHINE`.
    WrongMachine { expected: u16, actual: u16 },
    /// `e_ehsize` or `e_phentsize` does not match standard ELF64 sizes (64 / 56).
    InvalidHeaderSize,
    /// Program header offset/count overflows or extends beyond the image buffer.
    InvalidProgramHeaderTable,
    /// A `PT_LOAD` segment has `p_filesz > p_memsz`, invalid alignment, or out-of-range addresses.
    InvalidSegment,
}

impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "ELF64 image is truncated"),
            Self::BadMagic => write!(f, "invalid ELF magic bytes"),
            Self::NotElf64 => write!(f, "ELF image is not 64-bit (ELFCLASS64)"),
            Self::NotLittleEndian => write!(f, "ELF image is not little-endian (ELFDATA2LSB)"),
            Self::BadVersion => write!(f, "unsupported ELF version"),
            Self::UnsupportedType(ty) => write!(f, "unsupported ELF type {ty:#x}"),
            Self::WrongMachine { expected, actual } => {
                write!(f, "ELF machine mismatch: expected {expected}, got {actual}")
            }
            Self::InvalidHeaderSize => write!(f, "invalid ELF64 header or phdr entry size"),
            Self::InvalidProgramHeaderTable => write!(f, "invalid ELF64 program header table"),
            Self::InvalidSegment => write!(f, "invalid ELF64 PT_LOAD segment"),
        }
    }
}

impl std::error::Error for ElfError {}

/// Parsed 64-byte ELF64 file header (`Elf64_Ehdr`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Elf64Header {
    pub e_ident: [u8; 16],
    pub e_type: u16,
    pub e_machine: u16,
    pub e_version: u32,
    pub e_entry: u64,
    pub e_phoff: u64,
    pub e_shoff: u64,
    pub e_flags: u32,
    pub e_ehsize: u16,
    pub e_phentsize: u16,
    pub e_phnum: u16,
    pub e_shentsize: u16,
    pub e_shnum: u16,
    pub e_shstrndx: u16,
}

impl Elf64Header {
    pub const SIZE: usize = 64;

    /// Parse and validate an ELF64 header for target architecture `A`.
    pub fn parse_for<A: Arch>(bytes: &[u8]) -> Result<Self, ElfError> {
        if bytes.len() < Self::SIZE {
            return Err(ElfError::Truncated);
        }
        let mut e_ident = [0u8; 16];
        e_ident.copy_from_slice(&bytes[0..16]);

        if e_ident[0..4] != ELF_MAGIC {
            return Err(ElfError::BadMagic);
        }
        if e_ident[4] != ELFCLASS64 {
            return Err(ElfError::NotElf64);
        }
        if e_ident[5] != ELFDATA2LSB {
            return Err(ElfError::NotLittleEndian);
        }
        if e_ident[6] != EV_CURRENT {
            return Err(ElfError::BadVersion);
        }

        let e_type = read_u16_le(bytes, 16);
        if e_type != ET_EXEC && e_type != ET_DYN {
            return Err(ElfError::UnsupportedType(e_type));
        }

        let e_machine = read_u16_le(bytes, 18);
        if e_machine != A::ELF_MACHINE {
            return Err(ElfError::WrongMachine {
                expected: A::ELF_MACHINE,
                actual: e_machine,
            });
        }

        let e_version = read_u32_le(bytes, 20);
        if e_version != u32::from(EV_CURRENT) {
            return Err(ElfError::BadVersion);
        }

        let e_entry = read_u64_le(bytes, 24);
        let e_phoff = read_u64_le(bytes, 32);
        let e_shoff = read_u64_le(bytes, 40);
        let e_flags = read_u32_le(bytes, 48);
        let e_ehsize = read_u16_le(bytes, 52);
        let e_phentsize = read_u16_le(bytes, 54);
        let e_phnum = read_u16_le(bytes, 56);
        let e_shentsize = read_u16_le(bytes, 58);
        let e_shnum = read_u16_le(bytes, 60);
        let e_shstrndx = read_u16_le(bytes, 62);

        if usize::from(e_ehsize) != Self::SIZE {
            return Err(ElfError::InvalidHeaderSize);
        }
        if e_phnum > 0 && usize::from(e_phentsize) != Elf64Phdr::SIZE {
            return Err(ElfError::InvalidHeaderSize);
        }

        Ok(Self {
            e_ident,
            e_type,
            e_machine,
            e_version,
            e_entry,
            e_phoff,
            e_shoff,
            e_flags,
            e_ehsize,
            e_phentsize,
            e_phnum,
            e_shentsize,
            e_shnum,
            e_shstrndx,
        })
    }

    /// Serialize this ELF64 header into its 64-byte little-endian binary encoding.
    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..16].copy_from_slice(&self.e_ident);
        out[16..18].copy_from_slice(&self.e_type.to_le_bytes());
        out[18..20].copy_from_slice(&self.e_machine.to_le_bytes());
        out[20..24].copy_from_slice(&self.e_version.to_le_bytes());
        out[24..32].copy_from_slice(&self.e_entry.to_le_bytes());
        out[32..40].copy_from_slice(&self.e_phoff.to_le_bytes());
        out[40..48].copy_from_slice(&self.e_shoff.to_le_bytes());
        out[48..52].copy_from_slice(&self.e_flags.to_le_bytes());
        out[52..54].copy_from_slice(&self.e_ehsize.to_le_bytes());
        out[54..56].copy_from_slice(&self.e_phentsize.to_le_bytes());
        out[56..58].copy_from_slice(&self.e_phnum.to_le_bytes());
        out[58..60].copy_from_slice(&self.e_shentsize.to_le_bytes());
        out[60..62].copy_from_slice(&self.e_shnum.to_le_bytes());
        out[62..64].copy_from_slice(&self.e_shstrndx.to_le_bytes());
        out
    }

    /// Parse and validate all program headers against the ELF image and Rule H2 layout of `A`.
    pub fn parse_phdrs_for<A: Arch>(&self, bytes: &[u8]) -> Result<Vec<Elf64Phdr>, ElfError> {
        let count = usize::from(self.e_phnum);
        if count == 0 {
            return Ok(Vec::new());
        }
        let phoff =
            usize::try_from(self.e_phoff).map_err(|_| ElfError::InvalidProgramHeaderTable)?;
        let table_size = count
            .checked_mul(Elf64Phdr::SIZE)
            .ok_or(ElfError::InvalidProgramHeaderTable)?;
        let table_end = phoff
            .checked_add(table_size)
            .ok_or(ElfError::InvalidProgramHeaderTable)?;
        if table_end > bytes.len() {
            return Err(ElfError::Truncated);
        }

        let file_len = bytes.len() as u64;
        let mut phdrs = Vec::with_capacity(count);
        for i in 0..count {
            let off = phoff + i * Elf64Phdr::SIZE;
            let phdr = Elf64Phdr::from_le_bytes(&bytes[off..off + Elf64Phdr::SIZE]);
            if phdr.p_type == PT_LOAD {
                phdr.validate_load_for::<A>(self.e_type, file_len)?;
            }
            phdrs.push(phdr);
        }
        Ok(phdrs)
    }
}

/// Parsed 56-byte ELF64 program header (`Elf64_Phdr`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Elf64Phdr {
    pub p_type: u32,
    pub p_flags: u32,
    pub p_offset: u64,
    pub p_vaddr: u64,
    pub p_paddr: u64,
    pub p_filesz: u64,
    pub p_memsz: u64,
    pub p_align: u64,
}

impl Elf64Phdr {
    pub const SIZE: usize = 56;

    pub fn from_le_bytes(bytes: &[u8]) -> Self {
        Self {
            p_type: read_u32_le(bytes, 0),
            p_flags: read_u32_le(bytes, 4),
            p_offset: read_u64_le(bytes, 8),
            p_vaddr: read_u64_le(bytes, 16),
            p_paddr: read_u64_le(bytes, 24),
            p_filesz: read_u64_le(bytes, 32),
            p_memsz: read_u64_le(bytes, 40),
            p_align: read_u64_le(bytes, 48),
        }
    }

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.p_type.to_le_bytes());
        out[4..8].copy_from_slice(&self.p_flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.p_offset.to_le_bytes());
        out[16..24].copy_from_slice(&self.p_vaddr.to_le_bytes());
        out[24..32].copy_from_slice(&self.p_paddr.to_le_bytes());
        out[32..40].copy_from_slice(&self.p_filesz.to_le_bytes());
        out[40..48].copy_from_slice(&self.p_memsz.to_le_bytes());
        out[48..56].copy_from_slice(&self.p_align.to_le_bytes());
        out
    }

    fn validate_load_for<A: Arch>(&self, e_type: u16, file_len: u64) -> Result<(), ElfError> {
        if self.p_filesz > self.p_memsz {
            return Err(ElfError::InvalidSegment);
        }
        let file_end = self
            .p_offset
            .checked_add(self.p_filesz)
            .ok_or(ElfError::InvalidSegment)?;
        if file_end > file_len {
            return Err(ElfError::Truncated);
        }
        if self.p_align > 1 {
            if !self.p_align.is_power_of_two() {
                return Err(ElfError::InvalidSegment);
            }
            if (self.p_offset & (self.p_align - 1)) != (self.p_vaddr & (self.p_align - 1)) {
                return Err(ElfError::InvalidSegment);
            }
        }
        if self.p_memsz > 0 {
            if self.p_vaddr.checked_add(self.p_memsz).is_none() {
                return Err(ElfError::InvalidSegment);
            }
            if e_type == ET_EXEC && !A::LAYOUT.is_user_mappable(self.p_vaddr, self.p_memsz) {
                return Err(ElfError::InvalidSegment);
            }
        }
        Ok(())
    }

    /// Validate that relocating this `PT_LOAD` segment by `load_base` (0 for `ET_EXEC`,
    /// page-aligned base for `ET_DYN`) lands cleanly inside `A::LAYOUT.user_mappable`.
    pub fn validate_mapped_range_for<A: Arch>(
        &self,
        load_base: u64,
    ) -> Result<(u64, u64), ElfError> {
        let vaddr = load_base
            .checked_add(self.p_vaddr)
            .ok_or(ElfError::InvalidSegment)?;
        if self.p_memsz == 0 {
            return Ok((vaddr, 0));
        }
        if !A::LAYOUT.is_user_mappable(vaddr, self.p_memsz) {
            return Err(ElfError::InvalidSegment);
        }
        Ok((vaddr, self.p_memsz))
    }
}

/// One `(key, value)` pair in the Linux ELF auxiliary vector (`auxv`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct AuxvEntry {
    pub key: u64,
    pub value: u64,
}

impl AuxvEntry {
    pub const fn new(key: u64, value: u64) -> Self {
        Self { key, value }
    }
}

/// Configuration for building a Linux ELF64 initial process stack.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitialStackConfig<'a> {
    /// Exclusive top (highest guest address) of the stack region; must be 16-byte aligned.
    pub stack_top: u64,
    /// `argv` strings (without trailing NUL bytes).
    pub argv: &'a [&'a [u8]],
    /// `envp` strings (without trailing NUL bytes).
    pub envp: &'a [&'a [u8]],
    /// Optional executable path for `AT_EXECFN`. If `None` and `argv` is non-empty, `argv[0]` is used.
    pub execfn: Option<&'a [u8]>,
    /// 16 random bytes exposed via `AT_RANDOM`.
    pub random_bytes: [u8; 16],
    /// Guest virtual address of the ELF program headers (`AT_PHDR`).
    pub phdr_addr: u64,
    /// Size of one ELF program header entry (`AT_PHENT`, normally 56).
    pub phent_size: u64,
    /// Number of ELF program header entries (`AT_PHNUM`).
    pub phnum: u64,
    /// Executable entry point (`AT_ENTRY`).
    pub entry: u64,
    /// Dynamic linker base address (`AT_BASE`), if an interpreter was loaded.
    pub interp_base: Option<u64>,
    pub uid: u64,
    pub euid: u64,
    pub gid: u64,
    pub egid: u64,
    pub secure: u64,
    pub clktck: u64,
    /// Optional additional architecture-specific `auxv` entries (e.g. `AT_HWCAP`, `AT_SYSINFO_EHDR`).
    pub extra_auxv: &'a [AuxvEntry],
}

impl<'a> Default for InitialStackConfig<'a> {
    fn default() -> Self {
        Self {
            stack_top: 0,
            argv: &[],
            envp: &[],
            execfn: None,
            random_bytes: [0u8; 16],
            phdr_addr: 0,
            phent_size: Elf64Phdr::SIZE as u64,
            phnum: 0,
            entry: 0,
            interp_base: None,
            uid: 0,
            euid: 0,
            gid: 0,
            egid: 0,
            secure: 0,
            clktck: 100,
            extra_auxv: &[],
        }
    }
}

/// Constructed initial guest stack image ready to be mapped/copied at `[sp, sp + bytes.len())`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitialStack {
    /// Resulting 16-byte-aligned initial guest stack pointer (`_start` `%rsp` / `sp`).
    pub sp: u64,
    /// Raw little-endian bytes spanning `[sp, stack_top)`.
    pub bytes: Vec<u8>,
    /// Guest address of the 16-byte `AT_RANDOM` buffer.
    pub random_addr: u64,
    /// Guest address of the NUL-terminated `AT_PLATFORM` string.
    pub platform_addr: u64,
    /// Guest address of the NUL-terminated `AT_EXECFN` string, if emitted.
    pub execfn_addr: Option<u64>,
    /// Guest addresses of each NUL-terminated `argv` string.
    pub argv_addrs: Vec<u64>,
    /// Guest addresses of each NUL-terminated `envp` string.
    pub envp_addrs: Vec<u64>,
}

/// Errors returned by [`build_initial_stack`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StackBuildError {
    /// `stack_top` is not 16-byte aligned.
    MisalignedStackTop,
    /// Stack region overflows, underflows, or falls outside `A::LAYOUT.user_mappable`.
    StackOutOfBounds,
    /// An `argv`, `envp`, or `execfn` byte slice contains an embedded NUL byte.
    InteriorNul,
}

impl fmt::Display for StackBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MisalignedStackTop => write!(f, "initial stack top must be 16-byte aligned"),
            Self::StackOutOfBounds => write!(f, "initial stack falls outside user-mappable layout"),
            Self::InteriorNul => write!(f, "initial stack string contains an interior NUL byte"),
        }
    }
}

impl std::error::Error for StackBuildError {}

/// Build a 16-byte-aligned Linux ELF64 initial guest stack image for architecture `A`.
///
/// Layout from `sp` (lowest address, 16-byte aligned) up to `config.stack_top`:
/// 1. `argc: u64`
/// 2. `argv[0..argc]` pointers + `NULL`
/// 3. `envp[0..envc]` pointers + `NULL`
/// 4. `auxv` `(key, value)` pairs terminated by `(AT_NULL, 0)`
/// 5. 0 or 8 bytes of alignment padding so `sp % 16 == 0`
/// 6. 16-byte `AT_RANDOM` bytes, `AT_PLATFORM` string, `argv` strings, `envp` strings, `AT_EXECFN` string
pub fn build_initial_stack<A: Arch>(
    config: &InitialStackConfig<'_>,
) -> Result<InitialStack, StackBuildError> {
    if !config.stack_top.is_multiple_of(16) {
        return Err(StackBuildError::MisalignedStackTop);
    }
    if config.stack_top <= A::LAYOUT.user_mappable.start
        || config.stack_top > A::LAYOUT.user_mappable.end
    {
        return Err(StackBuildError::StackOutOfBounds);
    }

    let execfn_bytes = config.execfn.or_else(|| config.argv.first().copied());
    if let Some(s) = execfn_bytes
        && s.contains(&0)
    {
        return Err(StackBuildError::InteriorNul);
    }
    for s in config.argv {
        if s.contains(&0) {
            return Err(StackBuildError::InteriorNul);
        }
    }
    for s in config.envp {
        if s.contains(&0) {
            return Err(StackBuildError::InteriorNul);
        }
    }

    let mut cursor = config.stack_top;

    // 1. Place strings and AT_RANDOM below stack_top.
    let execfn_addr = if let Some(s) = execfn_bytes {
        let len = (s.len() as u64)
            .checked_add(1)
            .ok_or(StackBuildError::StackOutOfBounds)?;
        cursor = cursor
            .checked_sub(len)
            .ok_or(StackBuildError::StackOutOfBounds)?;
        Some(cursor)
    } else {
        None
    };

    let mut envp_addrs = vec![0u64; config.envp.len()];
    for (idx, s) in config.envp.iter().enumerate().rev() {
        let len = (s.len() as u64)
            .checked_add(1)
            .ok_or(StackBuildError::StackOutOfBounds)?;
        cursor = cursor
            .checked_sub(len)
            .ok_or(StackBuildError::StackOutOfBounds)?;
        envp_addrs[idx] = cursor;
    }

    let mut argv_addrs = vec![0u64; config.argv.len()];
    for (idx, s) in config.argv.iter().enumerate().rev() {
        let len = (s.len() as u64)
            .checked_add(1)
            .ok_or(StackBuildError::StackOutOfBounds)?;
        cursor = cursor
            .checked_sub(len)
            .ok_or(StackBuildError::StackOutOfBounds)?;
        argv_addrs[idx] = cursor;
    }

    let platform = A::PLATFORM_NAME.as_bytes();
    let platform_len = (platform.len() as u64)
        .checked_add(1)
        .ok_or(StackBuildError::StackOutOfBounds)?;
    cursor = cursor
        .checked_sub(platform_len)
        .ok_or(StackBuildError::StackOutOfBounds)?;
    let platform_addr = cursor;

    // Keep AT_RANDOM 16-byte aligned.
    cursor &= !15u64;
    cursor = cursor
        .checked_sub(16)
        .ok_or(StackBuildError::StackOutOfBounds)?;
    let random_addr = cursor;

    // 2. Build auxiliary vector.
    let mut auxv = Vec::with_capacity(18 + config.extra_auxv.len());
    auxv.push(AuxvEntry::new(AT_PHDR, config.phdr_addr));
    auxv.push(AuxvEntry::new(AT_PHENT, config.phent_size));
    auxv.push(AuxvEntry::new(AT_PHNUM, config.phnum));
    auxv.push(AuxvEntry::new(AT_PAGESZ, A::PAGE_SIZE));
    if let Some(base) = config.interp_base {
        auxv.push(AuxvEntry::new(AT_BASE, base));
    }
    auxv.push(AuxvEntry::new(AT_FLAGS, 0));
    auxv.push(AuxvEntry::new(AT_ENTRY, config.entry));
    auxv.push(AuxvEntry::new(AT_UID, config.uid));
    auxv.push(AuxvEntry::new(AT_EUID, config.euid));
    auxv.push(AuxvEntry::new(AT_GID, config.gid));
    auxv.push(AuxvEntry::new(AT_EGID, config.egid));
    auxv.push(AuxvEntry::new(AT_SECURE, config.secure));
    auxv.push(AuxvEntry::new(AT_CLKTCK, config.clktck));
    auxv.push(AuxvEntry::new(AT_PLATFORM, platform_addr));
    auxv.push(AuxvEntry::new(AT_RANDOM, random_addr));
    if let Some(addr) = execfn_addr {
        auxv.push(AuxvEntry::new(AT_EXECFN, addr));
    }
    for &entry in config.extra_auxv {
        if entry.key != AT_NULL {
            auxv.push(entry);
        }
    }
    auxv.push(AuxvEntry::new(AT_NULL, 0));

    // 3. Compute exact pointer table size and align initial SP down to 16 bytes.
    let word_count = 1usize
        .checked_add(config.argv.len())
        .and_then(|n| n.checked_add(1))
        .and_then(|n| n.checked_add(config.envp.len()))
        .and_then(|n| n.checked_add(1))
        .and_then(|n| n.checked_add(auxv.len().checked_mul(2)?))
        .ok_or(StackBuildError::StackOutOfBounds)?;
    let table_bytes = (word_count as u64)
        .checked_mul(8)
        .ok_or(StackBuildError::StackOutOfBounds)?;
    let raw_sp = cursor
        .checked_sub(table_bytes)
        .ok_or(StackBuildError::StackOutOfBounds)?;
    let sp = raw_sp & !15u64;

    let total_len_u64 = config
        .stack_top
        .checked_sub(sp)
        .ok_or(StackBuildError::StackOutOfBounds)?;
    if !A::LAYOUT.is_user_mappable(sp, total_len_u64) {
        return Err(StackBuildError::StackOutOfBounds);
    }
    let total_len =
        usize::try_from(total_len_u64).map_err(|_| StackBuildError::StackOutOfBounds)?;
    let mut bytes = vec![0u8; total_len];

    // 4. Write argc, argv[], NULL, envp[], NULL, auxv[].
    let mut pos = 0usize;
    let mut push_u64 = |val: u64| {
        bytes[pos..pos + 8].copy_from_slice(&val.to_le_bytes());
        pos += 8;
    };

    push_u64(config.argv.len() as u64);
    for &addr in &argv_addrs {
        push_u64(addr);
    }
    push_u64(0);
    for &addr in &envp_addrs {
        push_u64(addr);
    }
    push_u64(0);
    for entry in &auxv {
        push_u64(entry.key);
        push_u64(entry.value);
    }

    // 5. Write AT_RANDOM bytes and NUL-terminated strings at their exact addresses.
    let off = |addr: u64| (addr - sp) as usize;

    let rand_off = off(random_addr);
    bytes[rand_off..rand_off + 16].copy_from_slice(&config.random_bytes);

    let plat_off = off(platform_addr);
    bytes[plat_off..plat_off + platform.len()].copy_from_slice(platform);
    bytes[plat_off + platform.len()] = 0;

    for (s, &addr) in config.argv.iter().zip(&argv_addrs) {
        let o = off(addr);
        bytes[o..o + s.len()].copy_from_slice(s);
        bytes[o + s.len()] = 0;
    }
    for (s, &addr) in config.envp.iter().zip(&envp_addrs) {
        let o = off(addr);
        bytes[o..o + s.len()].copy_from_slice(s);
        bytes[o + s.len()] = 0;
    }
    if let (Some(s), Some(addr)) = (execfn_bytes, execfn_addr) {
        let o = off(addr);
        bytes[o..o + s.len()].copy_from_slice(s);
        bytes[o + s.len()] = 0;
    }

    Ok(InitialStack {
        sp,
        bytes,
        random_addr,
        platform_addr,
        execfn_addr,
        argv_addrs,
        envp_addrs,
    })
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}
