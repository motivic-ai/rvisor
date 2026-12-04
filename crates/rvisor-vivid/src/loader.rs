//! Architecture-neutral ELF64 static kernel image loader.

use std::io::{self, Read, Seek, SeekFrom};

use crate::error::Error;
use crate::mem::{GuestAddress, GuestMemory};

/// ELF machine constant for AMD x86-64.
pub const EM_X86_64: u16 = 62; // /usr/include/elf.h:219 (EM_X86_64)
/// ELF machine constant for ARM AArch64.
pub const EM_AARCH64: u16 = 183; // /usr/include/elf.h:317 (EM_AARCH64)

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F']; // /usr/include/elf.h:104-116 (ELFMAG0..3)
const EI_CLASS: usize = 4; // /usr/include/elf.h:119 (EI_CLASS)
const ELFCLASS64: u8 = 2; // /usr/include/elf.h:122 (ELFCLASS64)
const EI_DATA: usize = 5; // /usr/include/elf.h:125 (EI_DATA)
const ELFDATA2LSB: u8 = 1; // /usr/include/elf.h:127 (ELFDATA2LSB)
const ET_EXEC: u16 = 2; // /usr/include/elf.h:160 (ET_EXEC)
const PT_LOAD: u32 = 1; // /usr/include/elf.h:718 (PT_LOAD)

const ELF64_EHDR_SIZE: usize = 64; // /usr/include/elf.h:81-97 (sizeof(Elf64_Ehdr))
const ELF64_PHDR_SIZE: u16 = 56; // /usr/include/elf.h:697-707 (sizeof(Elf64_Phdr))
const MAX_PROGRAM_HEADERS: u16 = 64; // fixed loader bound on e_phnum
const COPY_BUF_SIZE: usize = 64 * 1024; // fixed copy and zero-fill buffer size

const EHDR_TYPE_OFF: usize = 16; // /usr/include/elf.h:84 (Elf64_Ehdr.e_type)
const EHDR_MACHINE_OFF: usize = 18; // /usr/include/elf.h:85 (Elf64_Ehdr.e_machine)
const EHDR_ENTRY_OFF: usize = 24; // /usr/include/elf.h:87 (Elf64_Ehdr.e_entry)
const EHDR_PHOFF_OFF: usize = 32; // /usr/include/elf.h:88 (Elf64_Ehdr.e_phoff)
const EHDR_PHENTSIZE_OFF: usize = 54; // /usr/include/elf.h:92 (Elf64_Ehdr.e_phentsize)
const EHDR_PHNUM_OFF: usize = 56; // /usr/include/elf.h:93 (Elf64_Ehdr.e_phnum)

const PHDR_TYPE_OFF: usize = 0; // /usr/include/elf.h:699 (Elf64_Phdr.p_type)
const PHDR_OFFSET_OFF: usize = 8; // /usr/include/elf.h:701 (Elf64_Phdr.p_offset)
const PHDR_PADDR_OFF: usize = 24; // /usr/include/elf.h:703 (Elf64_Phdr.p_paddr)
const PHDR_FILESZ_OFF: usize = 32; // /usr/include/elf.h:704 (Elf64_Phdr.p_filesz)
const PHDR_MEMSZ_OFF: usize = 40; // /usr/include/elf.h:705 (Elf64_Phdr.p_memsz)

/// Physical bounds and entry point of a kernel loaded into guest memory.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LoadedKernel {
    /// Entry point guest physical address from `e_entry`.
    pub entry: GuestAddress,
    /// Lowest physical address loaded across all `PT_LOAD` segments.
    pub start: GuestAddress,
    /// Exclusive upper physical bound across all `PT_LOAD` segments.
    pub end: GuestAddress,
}

#[derive(Copy, Clone, Debug)]
struct LoadSegment {
    offset: u64,
    paddr: u64,
    filesz: u64,
    memsz: u64,
    mem_end: u64,
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, Error> {
    let end = off.checked_add(2).ok_or(Error::ElfArithmeticOverflow)?;
    let slice = buf.get(off..end).ok_or(Error::ElfTruncated)?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| Error::ElfTruncated)?;
    Ok(u16::from_le_bytes(arr))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, Error> {
    let end = off.checked_add(4).ok_or(Error::ElfArithmeticOverflow)?;
    let slice = buf.get(off..end).ok_or(Error::ElfTruncated)?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| Error::ElfTruncated)?;
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, Error> {
    let end = off.checked_add(8).ok_or(Error::ElfArithmeticOverflow)?;
    let slice = buf.get(off..end).ok_or(Error::ElfTruncated)?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| Error::ElfTruncated)?;
    Ok(u64::from_le_bytes(arr))
}

fn map_read_err(err: io::Error) -> Error {
    if err.kind() == io::ErrorKind::UnexpectedEof {
        Error::ElfTruncated
    } else {
        Error::Io(err.kind())
    }
}

/// Validates and loads a little-endian `ET_EXEC` ELF64 kernel image into `mem`.
///
/// Loads every non-empty `PT_LOAD` segment by physical address (`p_paddr`) and takes `e_entry` as
/// a physical address, which is how an x86-64 `vmlinux` is linked. An image whose program headers
/// carry virtual addresses (such as an arm64 `vmlinux`) is refused as outside guest RAM
/// ([`Error::KernelOutsideRam`]). Any `p_memsz - p_filesz` tail is zero-filled; empty (`p_memsz == 0`)
/// `PT_LOAD` segments are validated and skipped, and non-`PT_LOAD` program headers are ignored.
/// All header and segment checks complete before any byte is written to `mem`.
pub fn load_elf_kernel<R: Read + Seek>(
    mem: &GuestMemory,
    image: &mut R,
    lowest: GuestAddress,
    machine: u16,
) -> Result<LoadedKernel, Error> {
    let file_len = image
        .seek(SeekFrom::End(0))
        .map_err(|e| Error::Io(e.kind()))?;
    if file_len < ELF64_EHDR_SIZE as u64 {
        return Err(Error::ElfTruncated);
    }
    image
        .seek(SeekFrom::Start(0))
        .map_err(|e| Error::Io(e.kind()))?;

    let mut ehdr = [0u8; ELF64_EHDR_SIZE];
    image.read_exact(&mut ehdr).map_err(map_read_err)?;

    let magic = ehdr.get(0..4).ok_or(Error::ElfTruncated)?;
    if magic != ELF_MAGIC {
        return Err(Error::ElfBadMagic);
    }
    let class = *ehdr.get(EI_CLASS).ok_or(Error::ElfTruncated)?;
    if class != ELFCLASS64 {
        return Err(Error::ElfUnsupportedClass(class));
    }
    let data = *ehdr.get(EI_DATA).ok_or(Error::ElfTruncated)?;
    if data != ELFDATA2LSB {
        return Err(Error::ElfUnsupportedEndianness(data));
    }

    let e_type = read_u16_le(&ehdr, EHDR_TYPE_OFF)?;
    if e_type != ET_EXEC {
        return Err(Error::ElfUnsupportedType(e_type));
    }
    let e_machine = read_u16_le(&ehdr, EHDR_MACHINE_OFF)?;
    if e_machine != machine {
        return Err(Error::ElfUnsupportedMachine {
            expected: machine,
            actual: e_machine,
        });
    }
    let e_entry = read_u64_le(&ehdr, EHDR_ENTRY_OFF)?;
    let e_phoff = read_u64_le(&ehdr, EHDR_PHOFF_OFF)?;
    let e_phentsize = read_u16_le(&ehdr, EHDR_PHENTSIZE_OFF)?;
    if e_phentsize != ELF64_PHDR_SIZE {
        return Err(Error::ElfInvalidProgramHeaderSize(e_phentsize));
    }
    let e_phnum = read_u16_le(&ehdr, EHDR_PHNUM_OFF)?;
    if e_phnum > MAX_PROGRAM_HEADERS {
        return Err(Error::ElfTooManyProgramHeaders {
            count: e_phnum,
            max: MAX_PROGRAM_HEADERS,
        });
    }
    if e_phnum == 0 {
        return Err(Error::ElfNoLoadSegments);
    }

    let ph_table_bytes = u64::from(e_phnum)
        .checked_mul(u64::from(ELF64_PHDR_SIZE))
        .ok_or(Error::ElfArithmeticOverflow)?;
    let ph_table_end = e_phoff
        .checked_add(ph_table_bytes)
        .ok_or(Error::ElfArithmeticOverflow)?;
    if ph_table_end > file_len {
        return Err(Error::ElfTruncated);
    }

    let ph_table_len = usize::try_from(ph_table_bytes).map_err(|_| Error::ElfArithmeticOverflow)?;
    let mut ph_buf = vec![0u8; ph_table_len];
    image
        .seek(SeekFrom::Start(e_phoff))
        .map_err(|e| Error::Io(e.kind()))?;
    image.read_exact(&mut ph_buf).map_err(map_read_err)?;

    let phdr_stride = usize::from(ELF64_PHDR_SIZE);
    let mut segments = Vec::with_capacity(usize::from(e_phnum));
    for idx in 0..usize::from(e_phnum) {
        let base = idx
            .checked_mul(phdr_stride)
            .ok_or(Error::ElfArithmeticOverflow)?;
        let end = base
            .checked_add(phdr_stride)
            .ok_or(Error::ElfArithmeticOverflow)?;
        let raw = ph_buf.get(base..end).ok_or(Error::ElfTruncated)?;

        let p_type = read_u32_le(raw, PHDR_TYPE_OFF)?;
        if p_type != PT_LOAD {
            continue;
        }
        let p_offset = read_u64_le(raw, PHDR_OFFSET_OFF)?;
        let p_paddr = read_u64_le(raw, PHDR_PADDR_OFF)?;
        let p_filesz = read_u64_le(raw, PHDR_FILESZ_OFF)?;
        let p_memsz = read_u64_le(raw, PHDR_MEMSZ_OFF)?;

        if p_filesz > p_memsz {
            return Err(Error::ElfFileSizeExceedsMemSize {
                filesz: p_filesz,
                memsz: p_memsz,
            });
        }
        let file_end = p_offset
            .checked_add(p_filesz)
            .ok_or(Error::ElfArithmeticOverflow)?;
        if file_end > file_len {
            return Err(Error::ElfSegmentOutOfFileBounds {
                offset: p_offset,
                size: p_filesz,
                file_len,
            });
        }
        let mem_end = p_paddr
            .checked_add(p_memsz)
            .ok_or(Error::ElfArithmeticOverflow)?;
        if p_paddr < lowest.raw() {
            return Err(Error::ElfSegmentBelowLowest {
                paddr: p_paddr,
                lowest: lowest.raw(),
            });
        }
        mem.check_range(GuestAddress(p_paddr), p_memsz)
            .map_err(|_| Error::KernelOutsideRam {
                kernel_start: p_paddr,
                kernel_end: mem_end,
            })?;
        if p_memsz == 0 {
            continue;
        }

        segments.push(LoadSegment {
            offset: p_offset,
            paddr: p_paddr,
            filesz: p_filesz,
            memsz: p_memsz,
            mem_end,
        });
    }

    if segments.is_empty() {
        return Err(Error::ElfNoLoadSegments);
    }

    for (i, a) in segments.iter().enumerate() {
        if let Some(rest) = segments.get(i.saturating_add(1)..) {
            for b in rest {
                if a.paddr < b.mem_end && b.paddr < a.mem_end {
                    return Err(Error::ElfOverlappingSegments);
                }
            }
        }
    }

    let entry_valid = segments
        .iter()
        .any(|s| e_entry >= s.paddr && e_entry < s.mem_end);
    if !entry_valid {
        return Err(Error::ElfEntryOutsideSegments { entry: e_entry });
    }

    let mut min_start = u64::MAX;
    let mut max_end = 0u64;
    for seg in &segments {
        if seg.paddr < min_start {
            min_start = seg.paddr;
        }
        if seg.mem_end > max_end {
            max_end = seg.mem_end;
        }
    }

    let mut buf = vec![0u8; COPY_BUF_SIZE];
    for seg in &segments {
        if seg.filesz > 0 {
            image
                .seek(SeekFrom::Start(seg.offset))
                .map_err(|e| Error::Io(e.kind()))?;
            let mut remaining = seg.filesz;
            let mut dst = seg.paddr;
            while remaining > 0 {
                let chunk = usize::try_from(remaining.min(COPY_BUF_SIZE as u64))
                    .map_err(|_| Error::ElfArithmeticOverflow)?;
                let slice = buf.get_mut(..chunk).ok_or(Error::ElfArithmeticOverflow)?;
                image.read_exact(slice).map_err(map_read_err)?;
                mem.write(GuestAddress(dst), slice)?;
                dst = dst
                    .checked_add(chunk as u64)
                    .ok_or(Error::ElfArithmeticOverflow)?;
                remaining -= chunk as u64;
            }
        }

        let zero_len = seg
            .memsz
            .checked_sub(seg.filesz)
            .ok_or(Error::ElfArithmeticOverflow)?;
        if zero_len > 0 {
            let fill_len = usize::try_from(zero_len.min(COPY_BUF_SIZE as u64))
                .map_err(|_| Error::ElfArithmeticOverflow)?;
            if let Some(prefix) = buf.get_mut(..fill_len) {
                prefix.fill(0);
            }
            let mut remaining = zero_len;
            let mut dst = seg
                .paddr
                .checked_add(seg.filesz)
                .ok_or(Error::ElfArithmeticOverflow)?;
            while remaining > 0 {
                let chunk = usize::try_from(remaining.min(COPY_BUF_SIZE as u64))
                    .map_err(|_| Error::ElfArithmeticOverflow)?;
                let slice = buf.get(..chunk).ok_or(Error::ElfArithmeticOverflow)?;
                mem.write(GuestAddress(dst), slice)?;
                dst = dst
                    .checked_add(chunk as u64)
                    .ok_or(Error::ElfArithmeticOverflow)?;
                remaining -= chunk as u64;
            }
        }
    }

    Ok(LoadedKernel {
        entry: GuestAddress(e_entry),
        start: GuestAddress(min_start),
        end: GuestAddress(max_end),
    })
}

#[cfg(test)]
#[path = "loader_test.rs"]
mod tests;
