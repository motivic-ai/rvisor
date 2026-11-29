//! Architecture-generic ELF64 validation and 16-byte-aligned initial guest stack builder.
//!
//! Parameterized by [`Arch`] so both `arm64` and `x86_64` share identical
//! ELF64 header/program-header parsing and System V initial stack construction
//! (`argc`, `argv`, `envp`, `auxv`, `AT_RANDOM`, `AT_PLATFORM`, `AT_EXECFN`).

use core::fmt;
use core::ops::Range;

use rvisor_kernel_abi::elf::{
    AT_EXECFN, AT_NULL, AT_PAGESZ, AT_PLATFORM, AT_RANDOM, ELF_MAGIC, ELFCLASS64, ELFDATA2LSB,
    ET_DYN, ET_EXEC, EV_CURRENT, PF_R, PF_W, PF_X, PT_LOAD, PT_NULL, PT_PHDR,
};

use crate::Arch;

/// Exact size in bytes of an `Elf64_Ehdr` structure.
pub const ELF64_EHDR_SIZE: usize = 64;

/// Exact size in bytes of an `Elf64_Phdr` structure.
pub const ELF64_PHDR_SIZE: usize = 56;

/// `e_ident` byte indices.
pub const EI_CLASS: usize = 4;
pub const EI_DATA: usize = 5;
pub const EI_VERSION: usize = 6;
pub const EI_OSABI: usize = 7;
pub const EI_ABIVERSION: usize = 8;

/// Required initial guest stack alignment (System V ABI for AArch64 and x86-64).
pub const INITIAL_STACK_ALIGN: u64 = 16;

/// Size in bytes of the `AT_RANDOM` payload on the initial guest stack.
pub const AT_RANDOM_SIZE: usize = 16;

/// Errors returned while parsing or validating an ELF64 executable image.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ElfError {
    /// Input slice is shorter than required for an ELF64 header or program header.
    TooShort { expected: usize, actual: usize },
    /// `e_ident[0..4]` did not match `0x7F 'E' 'L' 'F'`.
    BadMagic([u8; 4]),
    /// `e_ident[EI_CLASS]` was not `ELFCLASS64`.
    UnsupportedClass(u8),
    /// `e_ident[EI_DATA]` was not `ELFDATA2LSB` (little-endian).
    UnsupportedEndianness(u8),
    /// `e_ident[EI_VERSION]` or `e_version` was not `EV_CURRENT`.
    UnsupportedVersion(u32),
    /// `e_type` was neither `ET_EXEC` nor `ET_DYN`.
    UnsupportedType(u16),
    /// `e_machine` did not match `A::ELF_MACHINE`.
    MachineMismatch { expected: u16, actual: u16 },
    /// `e_ehsize` did not equal `ELF64_EHDR_SIZE` (64).
    InvalidHeaderSize { expected: u16, actual: u16 },
    /// `e_phentsize` did not equal `ELF64_PHDR_SIZE` (56).
    InvalidPhdrEntrySize { expected: u16, actual: u16 },
    /// Executable contains zero program headers (`e_phnum == 0`).
    NoProgramHeaders,
    /// Program header table `[e_phoff, e_phoff + e_phnum * 56)` overflows or exceeds the image.
    ProgramHeaderTableOutOfBounds {
        phoff: u64,
        phnum: u16,
        image_len: usize,
    },
    /// Program header at `index` violates ELF64 bounds or alignment invariants.
    InvalidProgramHeader { index: usize },
}

impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { expected, actual } => {
                write!(
                    f,
                    "ELF64 buffer too short: expected at least {expected} bytes, got {actual}"
                )
            }
            Self::BadMagic(magic) => write!(f, "invalid ELF magic {magic:02x?}"),
            Self::UnsupportedClass(class) => write!(f, "unsupported ELF class {class}"),
            Self::UnsupportedEndianness(data) => write!(f, "unsupported ELF endianness {data}"),
            Self::UnsupportedVersion(ver) => write!(f, "unsupported ELF version {ver}"),
            Self::UnsupportedType(ty) => write!(f, "unsupported ELF type {ty:#x}"),
            Self::MachineMismatch { expected, actual } => {
                write!(f, "ELF machine mismatch: expected {expected}, got {actual}")
            }
            Self::InvalidHeaderSize { expected, actual } => write!(
                f,
                "invalid ELF64 header size: expected {expected}, got {actual}"
            ),
            Self::InvalidPhdrEntrySize { expected, actual } => write!(
                f,
                "invalid ELF64 program header entry size: expected {expected}, got {actual}"
            ),
            Self::NoProgramHeaders => write!(f, "ELF64 binary has zero program headers"),
            Self::ProgramHeaderTableOutOfBounds {
                phoff,
                phnum,
                image_len,
            } => write!(
                f,
                "ELF64 program header table (phoff={phoff:#x}, phnum={phnum}) exceeds image size {image_len}"
            ),
            Self::InvalidProgramHeader { index } => {
                write!(f, "invalid ELF64 program header at index {index}")
            }
        }
    }
}

impl core::error::Error for ElfError {}

/// Parsed 64-byte little-endian ELF64 file header (`Elf64_Ehdr`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Elf64Ehdr {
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

impl Elf64Ehdr {
    /// Parse a 64-byte little-endian ELF64 header from the start of `bytes`.
    pub fn parse(bytes: &[u8]) -> Result<Self, ElfError> {
        if bytes.len() < ELF64_EHDR_SIZE {
            return Err(ElfError::TooShort {
                expected: ELF64_EHDR_SIZE,
                actual: bytes.len(),
            });
        }
        let mut e_ident = [0u8; 16];
        e_ident.copy_from_slice(&bytes[0..16]);
        Ok(Self {
            e_ident,
            e_type: read_u16_le(bytes, 16),
            e_machine: read_u16_le(bytes, 18),
            e_version: read_u32_le(bytes, 20),
            e_entry: read_u64_le(bytes, 24),
            e_phoff: read_u64_le(bytes, 32),
            e_shoff: read_u64_le(bytes, 40),
            e_flags: read_u32_le(bytes, 48),
            e_ehsize: read_u16_le(bytes, 52),
            e_phentsize: read_u16_le(bytes, 54),
            e_phnum: read_u16_le(bytes, 56),
            e_shentsize: read_u16_le(bytes, 58),
            e_shnum: read_u16_le(bytes, 60),
            e_shstrndx: read_u16_le(bytes, 62),
        })
    }

    /// Serialize this header into its 64-byte little-endian ELF64 wire format.
    pub fn to_bytes(&self) -> [u8; ELF64_EHDR_SIZE] {
        let mut out = [0u8; ELF64_EHDR_SIZE];
        out[0..16].copy_from_slice(&self.e_ident);
        write_u16_le(&mut out, 16, self.e_type);
        write_u16_le(&mut out, 18, self.e_machine);
        write_u32_le(&mut out, 20, self.e_version);
        write_u64_le(&mut out, 24, self.e_entry);
        write_u64_le(&mut out, 32, self.e_phoff);
        write_u64_le(&mut out, 40, self.e_shoff);
        write_u32_le(&mut out, 48, self.e_flags);
        write_u16_le(&mut out, 52, self.e_ehsize);
        write_u16_le(&mut out, 54, self.e_phentsize);
        write_u16_le(&mut out, 56, self.e_phnum);
        write_u16_le(&mut out, 58, self.e_shentsize);
        write_u16_le(&mut out, 60, self.e_shnum);
        write_u16_le(&mut out, 62, self.e_shstrndx);
        out
    }

    /// Validate header identification, executable type, target machine, and header sizes for `A`.
    pub fn validate_for<A: Arch>(&self) -> Result<(), ElfError> {
        let magic = [
            self.e_ident[0],
            self.e_ident[1],
            self.e_ident[2],
            self.e_ident[3],
        ];
        if magic != ELF_MAGIC {
            return Err(ElfError::BadMagic(magic));
        }
        if self.e_ident[EI_CLASS] != ELFCLASS64 {
            return Err(ElfError::UnsupportedClass(self.e_ident[EI_CLASS]));
        }
        if self.e_ident[EI_DATA] != ELFDATA2LSB {
            return Err(ElfError::UnsupportedEndianness(self.e_ident[EI_DATA]));
        }
        if self.e_ident[EI_VERSION] != EV_CURRENT {
            return Err(ElfError::UnsupportedVersion(u32::from(
                self.e_ident[EI_VERSION],
            )));
        }
        if self.e_version != u32::from(EV_CURRENT) {
            return Err(ElfError::UnsupportedVersion(self.e_version));
        }
        if self.e_type != ET_EXEC && self.e_type != ET_DYN {
            return Err(ElfError::UnsupportedType(self.e_type));
        }
        if self.e_machine != A::ELF_MACHINE {
            return Err(ElfError::MachineMismatch {
                expected: A::ELF_MACHINE,
                actual: self.e_machine,
            });
        }
        if self.e_ehsize != ELF64_EHDR_SIZE as u16 {
            return Err(ElfError::InvalidHeaderSize {
                expected: ELF64_EHDR_SIZE as u16,
                actual: self.e_ehsize,
            });
        }
        if self.e_phentsize != ELF64_PHDR_SIZE as u16 {
            return Err(ElfError::InvalidPhdrEntrySize {
                expected: ELF64_PHDR_SIZE as u16,
                actual: self.e_phentsize,
            });
        }
        Ok(())
    }

    /// Parse and validate an ELF64 header for target architecture `A`.
    pub fn parse_and_validate<A: Arch>(bytes: &[u8]) -> Result<Self, ElfError> {
        let ehdr = Self::parse(bytes)?;
        ehdr.validate_for::<A>()?;
        Ok(ehdr)
    }

    /// Validate that the program header table fits within an image of `image_len` bytes,
    /// returning its byte range inside the image.
    pub fn validate_phdr_bounds(&self, image_len: usize) -> Result<Range<usize>, ElfError> {
        if self.e_phnum == 0 {
            return Err(ElfError::NoProgramHeaders);
        }
        if self.e_phentsize != ELF64_PHDR_SIZE as u16 {
            return Err(ElfError::InvalidPhdrEntrySize {
                expected: ELF64_PHDR_SIZE as u16,
                actual: self.e_phentsize,
            });
        }
        let table_size = u64::from(self.e_phnum)
            .checked_mul(u64::from(self.e_phentsize))
            .ok_or(ElfError::ProgramHeaderTableOutOfBounds {
                phoff: self.e_phoff,
                phnum: self.e_phnum,
                image_len,
            })?;
        let table_end = self.e_phoff.checked_add(table_size).ok_or(
            ElfError::ProgramHeaderTableOutOfBounds {
                phoff: self.e_phoff,
                phnum: self.e_phnum,
                image_len,
            },
        )?;
        let image_len_u64 =
            u64::try_from(image_len).map_err(|_| ElfError::ProgramHeaderTableOutOfBounds {
                phoff: self.e_phoff,
                phnum: self.e_phnum,
                image_len,
            })?;
        if table_end > image_len_u64 {
            return Err(ElfError::ProgramHeaderTableOutOfBounds {
                phoff: self.e_phoff,
                phnum: self.e_phnum,
                image_len,
            });
        }
        let start =
            usize::try_from(self.e_phoff).map_err(|_| ElfError::ProgramHeaderTableOutOfBounds {
                phoff: self.e_phoff,
                phnum: self.e_phnum,
                image_len,
            })?;
        let end =
            usize::try_from(table_end).map_err(|_| ElfError::ProgramHeaderTableOutOfBounds {
                phoff: self.e_phoff,
                phnum: self.e_phnum,
                image_len,
            })?;
        Ok(start..end)
    }

    /// Returns `true` if this header describes a position-independent executable (`ET_DYN`).
    pub const fn is_pie(&self) -> bool {
        self.e_type == ET_DYN
    }
}

/// Parsed 56-byte little-endian ELF64 program header (`Elf64_Phdr`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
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
    /// Parse a 56-byte little-endian ELF64 program header from the start of `bytes`.
    pub fn parse(bytes: &[u8]) -> Result<Self, ElfError> {
        if bytes.len() < ELF64_PHDR_SIZE {
            return Err(ElfError::TooShort {
                expected: ELF64_PHDR_SIZE,
                actual: bytes.len(),
            });
        }
        Ok(Self {
            p_type: read_u32_le(bytes, 0),
            p_flags: read_u32_le(bytes, 4),
            p_offset: read_u64_le(bytes, 8),
            p_vaddr: read_u64_le(bytes, 16),
            p_paddr: read_u64_le(bytes, 24),
            p_filesz: read_u64_le(bytes, 32),
            p_memsz: read_u64_le(bytes, 40),
            p_align: read_u64_le(bytes, 48),
        })
    }

    /// Serialize this program header into its 56-byte little-endian ELF64 wire format.
    pub fn to_bytes(&self) -> [u8; ELF64_PHDR_SIZE] {
        let mut out = [0u8; ELF64_PHDR_SIZE];
        write_u32_le(&mut out, 0, self.p_type);
        write_u32_le(&mut out, 4, self.p_flags);
        write_u64_le(&mut out, 8, self.p_offset);
        write_u64_le(&mut out, 16, self.p_vaddr);
        write_u64_le(&mut out, 24, self.p_paddr);
        write_u64_le(&mut out, 32, self.p_filesz);
        write_u64_le(&mut out, 40, self.p_memsz);
        write_u64_le(&mut out, 48, self.p_align);
        out
    }

    /// Validate segment file bounds, memory bounds, and alignment invariants against `image_len`.
    ///
    /// Per the ELF64 gABI, `PT_NULL` program headers mark unused slots whose remaining
    /// fields are ignored.
    pub fn validate_in_image(&self, index: usize, image_len: usize) -> Result<(), ElfError> {
        if self.p_type == PT_NULL {
            return Ok(());
        }
        let image_len_u64 =
            u64::try_from(image_len).map_err(|_| ElfError::InvalidProgramHeader { index })?;

        if self.p_filesz > 0 {
            let file_end = self
                .p_offset
                .checked_add(self.p_filesz)
                .ok_or(ElfError::InvalidProgramHeader { index })?;
            if file_end > image_len_u64 {
                return Err(ElfError::InvalidProgramHeader { index });
            }
        }

        if self.p_type == PT_LOAD {
            if self.p_filesz > self.p_memsz {
                return Err(ElfError::InvalidProgramHeader { index });
            }
            if self.p_vaddr.checked_add(self.p_memsz).is_none() {
                return Err(ElfError::InvalidProgramHeader { index });
            }
            if self.p_align > 1 {
                if !self.p_align.is_power_of_two() {
                    return Err(ElfError::InvalidProgramHeader { index });
                }
                if (self.p_vaddr & (self.p_align - 1)) != (self.p_offset & (self.p_align - 1)) {
                    return Err(ElfError::InvalidProgramHeader { index });
                }
            }
        }

        Ok(())
    }

    pub const fn is_load(&self) -> bool {
        self.p_type == PT_LOAD
    }

    pub const fn is_readable(&self) -> bool {
        (self.p_flags & PF_R) != 0
    }

    pub const fn is_writable(&self) -> bool {
        (self.p_flags & PF_W) != 0
    }

    pub const fn is_executable(&self) -> bool {
        (self.p_flags & PF_X) != 0
    }

    /// Validate that a `PT_LOAD` segment loaded at page-aligned `load_base`
    /// (`0` for `ET_EXEC`, PIE base for `ET_DYN`) falls strictly inside
    /// `A::LAYOUT.user_mappable` without wrapping.
    pub fn validate_mapped_range_for<A: Arch>(
        &self,
        index: usize,
        load_base: u64,
    ) -> Result<Range<u64>, ElfError> {
        if !load_base.is_multiple_of(A::PAGE_SIZE) {
            return Err(ElfError::InvalidProgramHeader { index });
        }
        let start = self
            .p_vaddr
            .checked_add(load_base)
            .ok_or(ElfError::InvalidProgramHeader { index })?;
        let end = start
            .checked_add(self.p_memsz)
            .ok_or(ElfError::InvalidProgramHeader { index })?;
        let page_start = start & !(A::PAGE_SIZE - 1);
        let page_end = end
            .checked_next_multiple_of(A::PAGE_SIZE)
            .ok_or(ElfError::InvalidProgramHeader { index })?;
        let mapped_len = page_end
            .checked_sub(page_start)
            .ok_or(ElfError::InvalidProgramHeader { index })?;
        if mapped_len == 0 {
            if !A::LAYOUT.user_mappable.contains(start) {
                return Err(ElfError::InvalidProgramHeader { index });
            }
        } else if !A::LAYOUT.is_user_mappable(page_start, mapped_len) {
            return Err(ElfError::InvalidProgramHeader { index });
        }
        Ok(page_start..page_end)
    }
}

/// Validated ELF64 file header paired with all parsed program headers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedElf64 {
    pub ehdr: Elf64Ehdr,
    pub phdrs: Vec<Elf64Phdr>,
}

impl ParsedElf64 {
    /// Compute the runtime virtual address of the program header table (`AT_PHDR`)
    /// given a segment `load_bias` (`0` for `ET_EXEC`, PIE base for `ET_DYN`).
    pub fn phdr_vaddr(&self, load_bias: u64) -> Option<u64> {
        if let Some(phdr_seg) = self.phdrs.iter().find(|p| p.p_type == PT_PHDR) {
            return load_bias.checked_add(phdr_seg.p_vaddr);
        }
        let phoff = self.ehdr.e_phoff;
        let phdr_table_size = u64::from(self.ehdr.e_phnum) * u64::from(self.ehdr.e_phentsize);
        let phdr_end = phoff.checked_add(phdr_table_size)?;
        for seg in self.phdrs.iter().filter(|p| p.p_type == PT_LOAD) {
            let Some(seg_file_end) = seg.p_offset.checked_add(seg.p_filesz) else {
                continue;
            };
            if phoff >= seg.p_offset && phdr_end <= seg_file_end {
                let delta = phoff - seg.p_offset;
                return load_bias.checked_add(seg.p_vaddr)?.checked_add(delta);
            }
        }
        None
    }
}

/// Parse and validate an ELF64 executable image and its program header table for `A`.
pub fn parse_elf64<A: Arch>(image: &[u8]) -> Result<ParsedElf64, ElfError> {
    let ehdr = Elf64Ehdr::parse_and_validate::<A>(image)?;
    let phdr_range = ehdr.validate_phdr_bounds(image.len())?;
    let mut phdrs = Vec::with_capacity(usize::from(ehdr.e_phnum));
    for index in 0..usize::from(ehdr.e_phnum) {
        let offset = phdr_range.start + index * ELF64_PHDR_SIZE;
        let phdr = Elf64Phdr::parse(&image[offset..offset + ELF64_PHDR_SIZE])?;
        phdr.validate_in_image(index, image.len())?;
        phdrs.push(phdr);
    }
    Ok(ParsedElf64 { ehdr, phdrs })
}

/// Single `(key, val)` pair in the Linux ELF auxiliary vector (`Elf64_auxv_t`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AuxvEntry {
    pub key: u64,
    pub val: u64,
}

impl AuxvEntry {
    pub const fn new(key: u64, val: u64) -> Self {
        Self { key, val }
    }
}

/// Errors returned while constructing an initial guest stack image.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StackError {
    /// Stack layout underflowed `stack_top` or exceeded addressable range.
    StackOverflow,
    /// An `argv`, `envp`, `execfn`, or platform string contained an interior NUL byte.
    InteriorNul,
    /// Caller provided duplicate non-`AT_NULL` keys in `InitialStackSpec::auxv`.
    DuplicateAuxvKey(u64),
}

impl fmt::Display for StackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StackOverflow => write!(f, "initial guest stack layout overflows stack_top"),
            Self::InteriorNul => write!(f, "initial guest stack string contains interior NUL byte"),
            Self::DuplicateAuxvKey(key) => {
                write!(
                    f,
                    "duplicate auxiliary vector key {key} in InitialStackSpec"
                )
            }
        }
    }
}

impl core::error::Error for StackError {}

/// Inputs for constructing a 16-byte-aligned Linux ELF initial guest stack.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitialStackSpec<'a> {
    /// High exclusive end of the guest stack (aligned down to 16 bytes if needed).
    pub stack_top: u64,
    /// Argument strings (`argv[0..argc]`), written NUL-terminated.
    pub argv: &'a [&'a [u8]],
    /// Environment strings (`envp[0..envc]`), written NUL-terminated.
    pub envp: &'a [&'a [u8]],
    /// Optional executable path string placed on the stack and emitted as `AT_EXECFN`.
    pub execfn: Option<&'a [u8]>,
    /// 16 random bytes placed on the stack and pointed to by `AT_RANDOM`.
    pub random: [u8; AT_RANDOM_SIZE],
    /// Caller-provided auxiliary vector entries (e.g., `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`,
    /// `AT_ENTRY`). Any `AT_NULL` entry in this slice is ignored; a single `(AT_NULL, 0)`
    /// terminator is always emitted at the end. `AT_PAGESZ`, `AT_RANDOM`, `AT_PLATFORM`, and
    /// `AT_EXECFN` (when `execfn` is `Some`) are added automatically if not already present.
    pub auxv: &'a [AuxvEntry],
}

/// Constructed initial guest stack image covering `[sp, stack_top)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitialStackImage {
    /// Initial guest stack pointer (`sp`), strictly 16-byte aligned (`sp % 16 == 0`).
    pub sp: u64,
    /// High exclusive end address (`sp + bytes.len() as u64`), 16-byte aligned.
    pub stack_top: u64,
    /// Contiguous serialized bytes covering `[sp, stack_top)`.
    pub bytes: Vec<u8>,
    /// Guest virtual address of each NUL-terminated `argv` string.
    pub argv_addrs: Vec<u64>,
    /// Guest virtual address of each NUL-terminated `envp` string.
    pub envp_addrs: Vec<u64>,
    /// Guest virtual address of the start of the `auxv` table.
    pub auxv_addr: u64,
    /// Auxiliary vector entries written before the terminating `(AT_NULL, 0)` pair.
    pub auxv: Vec<AuxvEntry>,
    /// Guest virtual address of the 16 `AT_RANDOM` bytes (16-byte aligned).
    ///
    /// Note: if the caller overrides `AT_RANDOM`, `AT_PLATFORM`, or `AT_EXECFN` explicitly
    /// in `InitialStackSpec::auxv`, these address fields still reflect the stack-allocated
    /// payloads rather than the overridden auxv value.
    pub random_addr: u64,
    /// Guest virtual address of the NUL-terminated `AT_PLATFORM` string (`A::PLATFORM_NAME`).
    pub platform_addr: u64,
    /// Guest virtual address of the NUL-terminated `AT_EXECFN` string, if provided.
    pub execfn_addr: Option<u64>,
}

impl InitialStackImage {
    /// Convert a guest virtual address within `[self.sp, self.stack_top)` to its byte offset
    /// in [`Self::bytes`].
    pub fn offset_of(&self, guest_addr: u64) -> Option<usize> {
        if guest_addr < self.sp || guest_addr >= self.stack_top {
            return None;
        }
        usize::try_from(guest_addr - self.sp).ok()
    }

    /// Read a little-endian `u64` from `guest_addr` inside this stack image.
    pub fn read_u64(&self, guest_addr: u64) -> Option<u64> {
        let off = self.offset_of(guest_addr)?;
        let end = off.checked_add(8)?;
        if end > self.bytes.len() {
            return None;
        }
        Some(read_u64_le(&self.bytes, off))
    }

    /// Return a slice of `len` bytes starting at `guest_addr` inside this stack image.
    pub fn slice(&self, guest_addr: u64, len: usize) -> Option<&[u8]> {
        let off = self.offset_of(guest_addr)?;
        let end = off.checked_add(len)?;
        self.bytes.get(off..end)
    }

    /// Read a NUL-terminated byte string starting at `guest_addr` (excluding the trailing NUL).
    pub fn read_cstr(&self, guest_addr: u64) -> Option<&[u8]> {
        let off = self.offset_of(guest_addr)?;
        let tail = self.bytes.get(off..)?;
        let nul = tail.iter().position(|&b| b == 0)?;
        Some(&tail[..nul])
    }
}

/// Construct a 16-byte-aligned initial Linux ELF guest stack image for architecture `A`.
pub fn build_initial_stack<A: Arch>(
    spec: &InitialStackSpec<'_>,
) -> Result<InitialStackImage, StackError> {
    let platform_bytes = A::PLATFORM_NAME.as_bytes();
    validate_no_nul(platform_bytes)?;
    if let Some(execfn) = spec.execfn {
        validate_no_nul(execfn)?;
    }
    for &arg in spec.argv {
        validate_no_nul(arg)?;
    }
    for &env in spec.envp {
        validate_no_nul(env)?;
    }

    let stack_top = spec.stack_top & !(INITIAL_STACK_ALIGN - 1);
    let mut cursor = stack_top;

    // 1. Place execfn, envp strings, argv strings, platform string, and 16 AT_RANDOM bytes
    //    growing downward from stack_top.
    let execfn_addr = if let Some(execfn) = spec.execfn {
        cursor = push_cstr_addr(cursor, execfn.len())?;
        Some(cursor)
    } else {
        None
    };

    let mut envp_addrs = vec![0u64; spec.envp.len()];
    for i in (0..spec.envp.len()).rev() {
        cursor = push_cstr_addr(cursor, spec.envp[i].len())?;
        envp_addrs[i] = cursor;
    }

    let mut argv_addrs = vec![0u64; spec.argv.len()];
    for i in (0..spec.argv.len()).rev() {
        cursor = push_cstr_addr(cursor, spec.argv[i].len())?;
        argv_addrs[i] = cursor;
    }

    cursor = push_cstr_addr(cursor, platform_bytes.len())?;
    let platform_addr = cursor;

    // Align AT_RANDOM payload to 16 bytes.
    cursor &= !(INITIAL_STACK_ALIGN - 1);
    cursor = cursor
        .checked_sub(AT_RANDOM_SIZE as u64)
        .ok_or(StackError::StackOverflow)?;
    let random_addr = cursor;
    let data_bottom = cursor;

    // 2. Assemble final auxv list (excluding AT_NULL; added as terminator during write).
    let mut auxv: Vec<AuxvEntry> = Vec::with_capacity(spec.auxv.len() + 4);
    let mut has_pagesz = false;
    let mut has_random = false;
    let mut has_platform = false;
    let mut has_execfn = false;

    for &entry in spec.auxv {
        if entry.key == AT_NULL {
            continue;
        }
        if auxv.iter().any(|existing| existing.key == entry.key) {
            return Err(StackError::DuplicateAuxvKey(entry.key));
        }
        match entry.key {
            AT_PAGESZ => has_pagesz = true,
            AT_RANDOM => has_random = true,
            AT_PLATFORM => has_platform = true,
            AT_EXECFN => has_execfn = true,
            _ => {}
        }
        auxv.push(entry);
    }
    if !has_pagesz {
        auxv.push(AuxvEntry::new(AT_PAGESZ, A::PAGE_SIZE));
    }
    if !has_random {
        auxv.push(AuxvEntry::new(AT_RANDOM, random_addr));
    }
    if !has_platform {
        auxv.push(AuxvEntry::new(AT_PLATFORM, platform_addr));
    }
    if let Some(addr) = execfn_addr
        && !has_execfn
    {
        auxv.push(AuxvEntry::new(AT_EXECFN, addr));
    }

    // 3. Compute pointer/auxv table size and align final SP down to 16 bytes.
    //    Words: argc (1) + argv (argc + 1) + envp (envc + 1) + auxv (2 * (auxv.len() + 1))
    let word_count = 1usize
        .checked_add(spec.argv.len())
        .and_then(|n| n.checked_add(1))
        .and_then(|n| n.checked_add(spec.envp.len()))
        .and_then(|n| n.checked_add(1))
        .and_then(|n| auxv.len().checked_add(1)?.checked_mul(2)?.checked_add(n))
        .ok_or(StackError::StackOverflow)?;
    let table_bytes = word_count.checked_mul(8).ok_or(StackError::StackOverflow)?;
    let table_bytes_u64 = u64::try_from(table_bytes).map_err(|_| StackError::StackOverflow)?;

    let raw_sp = data_bottom
        .checked_sub(table_bytes_u64)
        .ok_or(StackError::StackOverflow)?;
    let sp = raw_sp & !(INITIAL_STACK_ALIGN - 1);

    let total_len = usize::try_from(stack_top - sp).map_err(|_| StackError::StackOverflow)?;
    let mut bytes = vec![0u8; total_len];

    // 4. Write argc, argv[], NULL, envp[], NULL, auxv[], (AT_NULL, 0) starting at offset 0 (sp).
    let mut off = 0usize;
    let argc_u64 = u64::try_from(spec.argv.len()).map_err(|_| StackError::StackOverflow)?;
    write_u64_le(&mut bytes, off, argc_u64);
    off += 8;

    for &addr in &argv_addrs {
        write_u64_le(&mut bytes, off, addr);
        off += 8;
    }
    write_u64_le(&mut bytes, off, 0);
    off += 8;

    for &addr in &envp_addrs {
        write_u64_le(&mut bytes, off, addr);
        off += 8;
    }
    write_u64_le(&mut bytes, off, 0);
    off += 8;

    let auxv_addr = sp + off as u64;
    for entry in &auxv {
        write_u64_le(&mut bytes, off, entry.key);
        off += 8;
        write_u64_le(&mut bytes, off, entry.val);
        off += 8;
    }
    write_u64_le(&mut bytes, off, AT_NULL);
    off += 8;
    write_u64_le(&mut bytes, off, 0);
    off += 8;
    debug_assert_eq!(off, table_bytes);
    debug_assert!(sp + off as u64 <= data_bottom);

    // 5. Write AT_RANDOM bytes and NUL-terminated string payloads at their exact offsets.
    let random_off = (random_addr - sp) as usize;
    bytes[random_off..random_off + AT_RANDOM_SIZE].copy_from_slice(&spec.random);

    write_cstr(&mut bytes, (platform_addr - sp) as usize, platform_bytes);
    for (i, &addr) in argv_addrs.iter().enumerate() {
        write_cstr(&mut bytes, (addr - sp) as usize, spec.argv[i]);
    }
    for (i, &addr) in envp_addrs.iter().enumerate() {
        write_cstr(&mut bytes, (addr - sp) as usize, spec.envp[i]);
    }
    if let (Some(addr), Some(execfn)) = (execfn_addr, spec.execfn) {
        write_cstr(&mut bytes, (addr - sp) as usize, execfn);
    }

    Ok(InitialStackImage {
        sp,
        stack_top,
        bytes,
        argv_addrs,
        envp_addrs,
        auxv_addr,
        auxv,
        random_addr,
        platform_addr,
        execfn_addr,
    })
}

fn validate_no_nul(bytes: &[u8]) -> Result<(), StackError> {
    if bytes.contains(&0) {
        Err(StackError::InteriorNul)
    } else {
        Ok(())
    }
}

fn push_cstr_addr(cursor: u64, str_len: usize) -> Result<u64, StackError> {
    let total = str_len.checked_add(1).ok_or(StackError::StackOverflow)?;
    let total_u64 = u64::try_from(total).map_err(|_| StackError::StackOverflow)?;
    cursor
        .checked_sub(total_u64)
        .ok_or(StackError::StackOverflow)
}

fn write_cstr(dst: &mut [u8], offset: usize, bytes: &[u8]) {
    dst[offset..offset + bytes.len()].copy_from_slice(bytes);
    dst[offset + bytes.len()] = 0;
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

fn write_u16_le(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64::{ARM64_LAYOUT, Arm64};
    use rvisor_kernel_abi::elf::{
        AT_ENTRY, AT_PHDR, AT_PHENT, AT_PHNUM, EM_AARCH64, EM_X86_64, PT_GNU_STACK,
    };

    fn make_valid_arm64_ehdr(e_type: u16, phnum: u16) -> Elf64Ehdr {
        let mut e_ident = [0u8; 16];
        e_ident[0..4].copy_from_slice(&ELF_MAGIC);
        e_ident[EI_CLASS] = ELFCLASS64;
        e_ident[EI_DATA] = ELFDATA2LSB;
        e_ident[EI_VERSION] = EV_CURRENT;
        Elf64Ehdr {
            e_ident,
            e_type,
            e_machine: EM_AARCH64,
            e_version: u32::from(EV_CURRENT),
            e_entry: 0x40_1000,
            e_phoff: ELF64_EHDR_SIZE as u64,
            e_shoff: 0,
            e_flags: 0,
            e_ehsize: ELF64_EHDR_SIZE as u16,
            e_phentsize: ELF64_PHDR_SIZE as u16,
            e_phnum: phnum,
            e_shentsize: 0,
            e_shnum: 0,
            e_shstrndx: 0,
        }
    }

    fn make_minimal_elf_image(
        ehdr: &Elf64Ehdr,
        phdrs: &[Elf64Phdr],
        payload_len: usize,
    ) -> Vec<u8> {
        let mut img = Vec::new();
        img.extend_from_slice(&ehdr.to_bytes());
        for phdr in phdrs {
            img.extend_from_slice(&phdr.to_bytes());
        }
        img.resize(img.len() + payload_len, 0xCC);
        img
    }

    #[test]
    fn elf64_valid_exec_and_pie_parse_cleanly() {
        for e_type in [ET_EXEC, ET_DYN] {
            let ehdr = make_valid_arm64_ehdr(e_type, 2);
            let load = Elf64Phdr {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_X,
                p_offset: 0,
                p_vaddr: 0x40_0000,
                p_paddr: 0x40_0000,
                p_filesz: 256,
                p_memsz: 512,
                p_align: 4096,
            };
            let stack = Elf64Phdr {
                p_type: PT_GNU_STACK,
                p_flags: PF_R | PF_W,
                p_offset: 0,
                p_vaddr: 0,
                p_paddr: 0,
                p_filesz: 0,
                p_memsz: 0,
                p_align: 16,
            };
            let img = make_minimal_elf_image(&ehdr, &[load, stack], 256);
            let parsed = parse_elf64::<Arm64>(&img).expect("valid arm64 ELF64 must parse");
            assert_eq!(parsed.ehdr, ehdr);
            assert_eq!(parsed.phdrs, vec![load, stack]);
            assert_eq!(parsed.ehdr.is_pie(), e_type == ET_DYN);
            assert_eq!(
                parsed.phdr_vaddr(0),
                Some(0x40_0000 + ELF64_EHDR_SIZE as u64)
            );
            assert!(parsed.phdrs[0].is_load());
            assert!(parsed.phdrs[0].is_readable());
            assert!(!parsed.phdrs[0].is_writable());
            assert!(parsed.phdrs[0].is_executable());
        }
    }

    #[test]
    fn elf64_rejects_invalid_headers_and_bounds() {
        // Truncated header.
        assert_eq!(
            Elf64Ehdr::parse(&[0u8; 63]),
            Err(ElfError::TooShort {
                expected: 64,
                actual: 63
            })
        );

        // Bad magic.
        let mut bad = make_valid_arm64_ehdr(ET_EXEC, 1);
        bad.e_ident[0] = 0x00;
        assert_eq!(
            bad.validate_for::<Arm64>(),
            Err(ElfError::BadMagic([0x00, b'E', b'L', b'F']))
        );

        // Wrong class (ELFCLASS32 = 1).
        let mut bad = make_valid_arm64_ehdr(ET_EXEC, 1);
        bad.e_ident[EI_CLASS] = 1;
        assert_eq!(
            bad.validate_for::<Arm64>(),
            Err(ElfError::UnsupportedClass(1))
        );

        // Wrong endianness (ELFDATA2MSB = 2).
        let mut bad = make_valid_arm64_ehdr(ET_EXEC, 1);
        bad.e_ident[EI_DATA] = 2;
        assert_eq!(
            bad.validate_for::<Arm64>(),
            Err(ElfError::UnsupportedEndianness(2))
        );

        // Wrong ident version.
        let mut bad = make_valid_arm64_ehdr(ET_EXEC, 1);
        bad.e_ident[EI_VERSION] = 2;
        assert_eq!(
            bad.validate_for::<Arm64>(),
            Err(ElfError::UnsupportedVersion(2))
        );

        // Wrong e_version.
        let mut bad = make_valid_arm64_ehdr(ET_EXEC, 1);
        bad.e_version = 0;
        assert_eq!(
            bad.validate_for::<Arm64>(),
            Err(ElfError::UnsupportedVersion(0))
        );

        // Wrong machine (x86-64 ELF validated as Arm64).
        let mut bad = make_valid_arm64_ehdr(ET_EXEC, 1);
        bad.e_machine = EM_X86_64;
        assert_eq!(
            bad.validate_for::<Arm64>(),
            Err(ElfError::MachineMismatch {
                expected: EM_AARCH64,
                actual: EM_X86_64
            })
        );

        // Unsupported e_type (ET_REL = 1).
        let mut bad = make_valid_arm64_ehdr(1, 1);
        bad.e_type = 1;
        assert_eq!(
            bad.validate_for::<Arm64>(),
            Err(ElfError::UnsupportedType(1))
        );

        // Invalid e_ehsize.
        let mut bad = make_valid_arm64_ehdr(ET_EXEC, 1);
        bad.e_ehsize = 52;
        assert_eq!(
            bad.validate_for::<Arm64>(),
            Err(ElfError::InvalidHeaderSize {
                expected: 64,
                actual: 52
            })
        );

        // Invalid e_phentsize.
        let mut bad = make_valid_arm64_ehdr(ET_EXEC, 1);
        bad.e_phentsize = 32;
        assert_eq!(
            bad.validate_for::<Arm64>(),
            Err(ElfError::InvalidPhdrEntrySize {
                expected: 56,
                actual: 32
            })
        );

        // Zero program headers.
        let zero_ph = make_valid_arm64_ehdr(ET_EXEC, 0);
        assert_eq!(
            parse_elf64::<Arm64>(&zero_ph.to_bytes()),
            Err(ElfError::NoProgramHeaders)
        );

        // Program header table out of bounds.
        let oob_ph = make_valid_arm64_ehdr(ET_EXEC, 2);
        let short_img = oob_ph.to_bytes();
        assert_eq!(
            parse_elf64::<Arm64>(&short_img),
            Err(ElfError::ProgramHeaderTableOutOfBounds {
                phoff: 64,
                phnum: 2,
                image_len: 64,
            })
        );

        // PT_LOAD with filesz > memsz.
        let ehdr = make_valid_arm64_ehdr(ET_EXEC, 1);
        let bad_seg = Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R,
            p_offset: 0,
            p_vaddr: 0x40_0000,
            p_paddr: 0x40_0000,
            p_filesz: 100,
            p_memsz: 64,
            p_align: 4096,
        };
        let img = make_minimal_elf_image(&ehdr, &[bad_seg], 128);
        assert_eq!(
            parse_elf64::<Arm64>(&img),
            Err(ElfError::InvalidProgramHeader { index: 0 })
        );

        // PT_LOAD with misaligned vaddr % align != offset % align.
        let bad_align_seg = Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R,
            p_offset: 0x10,
            p_vaddr: 0x40_0020,
            p_paddr: 0x40_0020,
            p_filesz: 32,
            p_memsz: 32,
            p_align: 4096,
        };
        let img = make_minimal_elf_image(&ehdr, &[bad_align_seg], 128);
        assert_eq!(
            parse_elf64::<Arm64>(&img),
            Err(ElfError::InvalidProgramHeader { index: 0 })
        );

        // PT_LOAD with non-power-of-two p_align.
        let non_pow2_seg = Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R,
            p_offset: 0,
            p_vaddr: 0x40_0000,
            p_paddr: 0x40_0000,
            p_filesz: 32,
            p_memsz: 32,
            p_align: 3000,
        };
        let img = make_minimal_elf_image(&ehdr, &[non_pow2_seg], 128);
        assert_eq!(
            parse_elf64::<Arm64>(&img),
            Err(ElfError::InvalidProgramHeader { index: 0 })
        );
    }

    #[test]
    fn initial_stack_alignment_holds_for_all_odd_even_combinations() {
        let arg_pool: [&[u8]; 5] = [b"a", b"bb", b"ccc", b"dddd", b"eeeee"];
        let env_pool: [&[u8]; 4] = [b"K=1", b"FOO=bar", b"X=", b"LONG_VAR=1234567890123"];
        let aux_pool = [
            AuxvEntry::new(AT_PHDR, 0x40_0040),
            AuxvEntry::new(AT_PHENT, 56),
            AuxvEntry::new(AT_PHNUM, 4),
            AuxvEntry::new(AT_ENTRY, 0x40_1000),
        ];
        let random = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];

        for argc in 0..=arg_pool.len() {
            for envc in 0..=env_pool.len() {
                for auxc in 0..=aux_pool.len() {
                    for execfn in [
                        None,
                        Some(&b"/bin/t"[..]),
                        Some(&b"/usr/local/bin/prog"[..]),
                    ] {
                        let spec = InitialStackSpec {
                            stack_top: ARM64_LAYOUT.default_stack_top,
                            argv: &arg_pool[..argc],
                            envp: &env_pool[..envc],
                            execfn,
                            random,
                            auxv: &aux_pool[..auxc],
                        };
                        let img = build_initial_stack::<Arm64>(&spec)
                            .expect("initial stack build must succeed");

                        assert_eq!(img.sp % 16, 0, "sp must be 16-byte aligned");
                        assert_eq!(img.random_addr % 16, 0, "AT_RANDOM must be 16-byte aligned");
                        assert_eq!(img.sp + img.bytes.len() as u64, img.stack_top);

                        // Walk the binary image from SP exactly as ld.so / musl _start does.
                        let mut p = img.sp;
                        assert_eq!(img.read_u64(p), Some(argc as u64));
                        p += 8;
                        for (i, &expected_arg) in arg_pool.iter().enumerate().take(argc) {
                            let ptr = img.read_u64(p).expect("argv ptr");
                            assert_eq!(ptr, img.argv_addrs[i]);
                            assert_eq!(img.read_cstr(ptr), Some(expected_arg));
                            p += 8;
                        }
                        assert_eq!(img.read_u64(p), Some(0));
                        p += 8;

                        for (i, &expected_env) in env_pool.iter().enumerate().take(envc) {
                            let ptr = img.read_u64(p).expect("envp ptr");
                            assert_eq!(ptr, img.envp_addrs[i]);
                            assert_eq!(img.read_cstr(ptr), Some(expected_env));
                            p += 8;
                        }
                        assert_eq!(img.read_u64(p), Some(0));
                        p += 8;

                        assert_eq!(p, img.auxv_addr);
                        for entry in &img.auxv {
                            assert_eq!(img.read_u64(p), Some(entry.key));
                            assert_eq!(img.read_u64(p + 8), Some(entry.val));
                            p += 16;
                        }
                        assert_eq!(img.read_u64(p), Some(AT_NULL));
                        assert_eq!(img.read_u64(p + 8), Some(0));

                        assert_eq!(img.slice(img.random_addr, 16), Some(&random[..]));
                        assert_eq!(
                            img.read_cstr(img.platform_addr),
                            Some(b"aarch64".as_slice())
                        );
                        if let Some(expected_execfn) = execfn {
                            let addr = img.execfn_addr.expect("execfn_addr");
                            assert_eq!(img.read_cstr(addr), Some(expected_execfn));
                        } else {
                            assert_eq!(img.execfn_addr, None);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn initial_stack_rejects_interior_nul_and_overflow() {
        let bad_arg = InitialStackSpec {
            stack_top: ARM64_LAYOUT.default_stack_top,
            argv: &[b"bad\0arg"],
            envp: &[],
            execfn: None,
            random: [0u8; 16],
            auxv: &[],
        };
        assert_eq!(
            build_initial_stack::<Arm64>(&bad_arg),
            Err(StackError::InteriorNul)
        );

        let bad_env = InitialStackSpec {
            stack_top: ARM64_LAYOUT.default_stack_top,
            argv: &[b"ok"],
            envp: &[b"KEY=val\0x"],
            execfn: None,
            random: [0u8; 16],
            auxv: &[],
        };
        assert_eq!(
            build_initial_stack::<Arm64>(&bad_env),
            Err(StackError::InteriorNul)
        );

        let bad_execfn = InitialStackSpec {
            stack_top: ARM64_LAYOUT.default_stack_top,
            argv: &[b"ok"],
            envp: &[],
            execfn: Some(b"/bin/\0bad"),
            random: [0u8; 16],
            auxv: &[],
        };
        assert_eq!(
            build_initial_stack::<Arm64>(&bad_execfn),
            Err(StackError::InteriorNul)
        );

        let tiny_top = InitialStackSpec {
            stack_top: 32,
            argv: &[b"prog"],
            envp: &[],
            execfn: None,
            random: [0u8; 16],
            auxv: &[],
        };
        assert_eq!(
            build_initial_stack::<Arm64>(&tiny_top),
            Err(StackError::StackOverflow)
        );
    }

    #[test]
    fn initial_stack_handles_unaligned_top_empty_strings_and_auxv_overrides() {
        let spec = InitialStackSpec {
            stack_top: ARM64_LAYOUT.default_stack_top - 3,
            argv: &[b"", b"arg1"],
            envp: &[b""],
            execfn: Some(b"/bin/app"),
            random: [0x5a; 16],
            auxv: &[
                AuxvEntry::new(AT_NULL, 0xdead), // must be ignored so real entries follow
                AuxvEntry::new(AT_PAGESZ, 16384),
            ],
        };
        let img = build_initial_stack::<Arm64>(&spec).expect("build must succeed");
        assert_eq!(img.stack_top, ARM64_LAYOUT.default_stack_top - 16);
        assert_eq!(img.sp % 16, 0);
        assert_eq!(img.read_cstr(img.argv_addrs[0]), Some(b"".as_slice()));
        assert_eq!(img.read_cstr(img.argv_addrs[1]), Some(b"arg1".as_slice()));
        assert_eq!(img.read_cstr(img.envp_addrs[0]), Some(b"".as_slice()));

        // Exactly one AT_PAGESZ (the caller's override) and no premature AT_NULL.
        let pagesz_entries: Vec<u64> = img
            .auxv
            .iter()
            .filter(|e| e.key == AT_PAGESZ)
            .map(|e| e.val)
            .collect();
        assert_eq!(pagesz_entries, vec![16384]);
        assert!(!img.auxv.iter().any(|e| e.key == AT_NULL));
    }

    #[test]
    fn elf64_pt_phdr_vaddr_and_segment_file_overflow() {
        let ehdr = make_valid_arm64_ehdr(ET_DYN, 2);
        let pt_phdr = Elf64Phdr {
            p_type: PT_PHDR,
            p_flags: PF_R,
            p_offset: 64,
            p_vaddr: 0x40,
            p_paddr: 0x40,
            p_filesz: 112,
            p_memsz: 112,
            p_align: 8,
        };
        let pt_load = Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R | PF_X,
            p_offset: 0,
            p_vaddr: 0,
            p_paddr: 0,
            p_filesz: 256,
            p_memsz: 256,
            p_align: 4096,
        };
        let img = make_minimal_elf_image(&ehdr, &[pt_phdr, pt_load], 256);
        let parsed = parse_elf64::<Arm64>(&img).expect("PIE with PT_PHDR");
        assert_eq!(
            parsed.phdr_vaddr(ARM64_LAYOUT.default_pie_base),
            Some(ARM64_LAYOUT.default_pie_base + 0x40)
        );

        // PT_LOAD whose file range exceeds image length must fail.
        let oob_load = Elf64Phdr {
            p_filesz: 9999,
            p_memsz: 9999,
            ..pt_load
        };
        let bad_img = make_minimal_elf_image(&ehdr, &[pt_phdr, oob_load], 128);
        assert_eq!(
            parse_elf64::<Arm64>(&bad_img),
            Err(ElfError::InvalidProgramHeader { index: 1 })
        );

        // PT_NULL program header with arbitrary undefined/garbage fields must be ignored.
        let ehdr3 = make_valid_arm64_ehdr(ET_DYN, 3);
        let pt_null = Elf64Phdr {
            p_type: PT_NULL,
            p_flags: 0xFFFF_FFFF,
            p_offset: u64::MAX - 8,
            p_vaddr: u64::MAX - 8,
            p_paddr: u64::MAX,
            p_filesz: 0x1000_0000,
            p_memsz: 0x10,
            p_align: 3, // non-power-of-two, ignored for PT_NULL
        };
        let img_with_null = make_minimal_elf_image(&ehdr3, &[pt_null, pt_phdr, pt_load], 256);
        let parsed_null = parse_elf64::<Arm64>(&img_with_null)
            .expect("PT_NULL must be ignored during validation");
        assert_eq!(parsed_null.phdrs.len(), 3);

        // Duplicate non-AT_NULL auxv keys must be rejected.
        let dup_spec = InitialStackSpec {
            stack_top: ARM64_LAYOUT.default_stack_top,
            argv: &[b"/bin/app"],
            envp: &[],
            execfn: None,
            random: [0u8; 16],
            auxv: &[
                AuxvEntry::new(AT_PAGESZ, 4096),
                AuxvEntry::new(AT_PAGESZ, 16384),
            ],
        };
        assert_eq!(
            build_initial_stack::<Arm64>(&dup_spec),
            Err(StackError::DuplicateAuxvKey(AT_PAGESZ))
        );
    }
}
