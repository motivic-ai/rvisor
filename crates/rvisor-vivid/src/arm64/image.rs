//! arm64 Linux flat `Image` kernel loader.
//!
//! Format source: Linux `Documentation/arch/arm64/booting.rst` ("Call the kernel image").

use std::io::{self, Read, Seek, SeekFrom};

use crate::arm64::layout::RAM_ALIGN;
use crate::error::Error;
use crate::loader::LoadedKernel;
use crate::mem::{GuestAddress, GuestMemory};

const IMAGE_HEADER_SIZE: usize = 64; // Documentation/arch/arm64/booting.rst ("Call the kernel image")
const IMAGE_TEXT_OFFSET_OFF: usize = 8; // Documentation/arch/arm64/booting.rst ("Call the kernel image")
const IMAGE_SIZE_OFF: usize = 16; // Documentation/arch/arm64/booting.rst ("Call the kernel image")
const IMAGE_FLAGS_OFF: usize = 24; // Documentation/arch/arm64/booting.rst ("Call the kernel image")
const IMAGE_MAGIC_OFF: usize = 56; // Documentation/arch/arm64/booting.rst ("Call the kernel image")

const IMAGE_MAGIC: u32 = 0x644d_5241; // "ARM\x64" little-endian; Documentation/arch/arm64/booting.rst
const IMAGE_FLAG_BIG_ENDIAN: u64 = 1 << 0; // Documentation/arch/arm64/booting.rst (flags bit 0)
const IMAGE_BASE_ALIGN: u64 = RAM_ALIGN; // 2 MiB; Documentation/arch/arm64/booting.rst
const COPY_BUF_SIZE: usize = 64 * 1024; // fixed copy and zero-fill buffer size

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, Error> {
    let slice = buf.get(off..off + 4).ok_or(Error::ImageTruncated)?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| Error::ImageTruncated)?;
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, Error> {
    let slice = buf.get(off..off + 8).ok_or(Error::ImageTruncated)?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| Error::ImageTruncated)?;
    Ok(u64::from_le_bytes(arr))
}

fn map_read_err(err: io::Error) -> Error {
    if err.kind() == io::ErrorKind::UnexpectedEof {
        Error::ImageTruncated
    } else {
        Error::Io(err.kind())
    }
}

/// Validates and loads a little-endian arm64 Linux `Image` into `mem` at `ram_base + text_offset`.
///
/// All header, alignment, overflow, and guest-memory range checks run before any byte is written.
/// Any remainder between the file length and `image_size` is zero-filled.
pub fn load_image_kernel<R: Read + Seek>(
    mem: &GuestMemory,
    image: &mut R,
    ram_base: GuestAddress,
) -> Result<LoadedKernel, Error> {
    if !ram_base.is_aligned(IMAGE_BASE_ALIGN) {
        return Err(Error::ImageBaseNotAligned {
            base: ram_base.raw(),
            align: IMAGE_BASE_ALIGN,
        });
    }

    let file_len = image
        .seek(SeekFrom::End(0))
        .map_err(|e| Error::Io(e.kind()))?;
    if file_len < IMAGE_HEADER_SIZE as u64 {
        return Err(Error::ImageTruncated);
    }
    image
        .seek(SeekFrom::Start(0))
        .map_err(|e| Error::Io(e.kind()))?;

    let mut hdr = [0u8; IMAGE_HEADER_SIZE];
    image.read_exact(&mut hdr).map_err(map_read_err)?;

    let magic = read_u32_le(&hdr, IMAGE_MAGIC_OFF)?;
    if magic != IMAGE_MAGIC {
        return Err(Error::ImageBadMagic);
    }

    let flags = read_u64_le(&hdr, IMAGE_FLAGS_OFF)?;
    if (flags & IMAGE_FLAG_BIG_ENDIAN) != 0 {
        return Err(Error::ImageBigEndian);
    }

    let image_size = read_u64_le(&hdr, IMAGE_SIZE_OFF)?;
    if image_size == 0 {
        return Err(Error::ImageZeroSize);
    }
    if file_len > image_size {
        return Err(Error::ImageFileExceedsImageSize {
            file_len,
            image_size,
        });
    }

    let text_offset = read_u64_le(&hdr, IMAGE_TEXT_OFFSET_OFF)?;
    if text_offset >= IMAGE_BASE_ALIGN {
        return Err(Error::ImageTextOffsetTooLarge {
            text_offset,
            limit: IMAGE_BASE_ALIGN,
        });
    }

    let start = ram_base.raw().saturating_add(text_offset);
    let end = start.saturating_add(image_size);
    mem.check_range(GuestAddress(start), image_size)
        .map_err(|_| Error::KernelOutsideRam {
            kernel_start: start,
            kernel_end: end,
        })?;

    image
        .seek(SeekFrom::Start(0))
        .map_err(|e| Error::Io(e.kind()))?;

    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut remaining = file_len;
    let mut dst = start;
    while remaining > 0 {
        let chunk = usize::try_from(remaining.min(COPY_BUF_SIZE as u64)).map_err(|_| {
            Error::AddressOverflow {
                addr: dst,
                len: remaining,
            }
        })?;
        let slice = buf.get_mut(..chunk).ok_or(Error::AddressOverflow {
            addr: dst,
            len: chunk as u64,
        })?;
        image.read_exact(slice).map_err(map_read_err)?;
        mem.write(GuestAddress(dst), slice)?;
        dst = dst
            .checked_add(chunk as u64)
            .ok_or(Error::AddressOverflow {
                addr: dst,
                len: chunk as u64,
            })?;
        remaining -= chunk as u64;
    }

    let zero_len = image_size - file_len;
    if zero_len > 0 {
        let fill_len = usize::try_from(zero_len.min(COPY_BUF_SIZE as u64)).map_err(|_| {
            Error::AddressOverflow {
                addr: dst,
                len: zero_len,
            }
        })?;
        if let Some(prefix) = buf.get_mut(..fill_len) {
            prefix.fill(0);
        }
        let mut remaining = zero_len;
        while remaining > 0 {
            let chunk = usize::try_from(remaining.min(COPY_BUF_SIZE as u64)).map_err(|_| {
                Error::AddressOverflow {
                    addr: dst,
                    len: remaining,
                }
            })?;
            let slice = buf.get(..chunk).ok_or(Error::AddressOverflow {
                addr: dst,
                len: chunk as u64,
            })?;
            mem.write(GuestAddress(dst), slice)?;
            dst = dst
                .checked_add(chunk as u64)
                .ok_or(Error::AddressOverflow {
                    addr: dst,
                    len: chunk as u64,
                })?;
            remaining -= chunk as u64;
        }
    }

    Ok(LoadedKernel {
        entry: GuestAddress(start),
        start: GuestAddress(start),
        end: GuestAddress(end),
    })
}

#[cfg(test)]
#[path = "image_tests.rs"]
mod tests;
