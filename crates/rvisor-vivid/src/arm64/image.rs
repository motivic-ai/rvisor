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

    let start = ram_base
        .raw()
        .checked_add(text_offset)
        .ok_or(Error::AddressOverflow {
            addr: ram_base.raw(),
            len: text_offset,
        })?;
    let end = start
        .checked_add(image_size)
        .ok_or(Error::AddressOverflow {
            addr: start,
            len: image_size,
        })?;

    mem.check_range(GuestAddress(start), image_size)?;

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
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::Arc;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

    use crate::arm64::layout::RAM_BASE;

    fn alloc_ram(bytes: usize) -> Arc<GuestRam> {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(bytes).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        host.release_region(region.id).expect("release_region");
        Arc::new(ram)
    }

    fn make_ram(bytes: usize) -> GuestMemory {
        GuestMemory::new([(RAM_BASE, alloc_ram(bytes))]).expect("GuestMemory::new")
    }

    fn build_image(text_offset: u64, image_size: u64, flags: u64, payload_len: usize) -> Vec<u8> {
        let total = IMAGE_HEADER_SIZE.max(payload_len);
        let mut img = vec![0u8; total];
        for (i, b) in img.iter_mut().enumerate().skip(IMAGE_HEADER_SIZE) {
            *b = (i & 0xff) as u8;
        }
        img[0..4].copy_from_slice(&0x1400_0001u32.to_le_bytes()); // code0: b +4
        img[IMAGE_TEXT_OFFSET_OFF..IMAGE_TEXT_OFFSET_OFF + 8]
            .copy_from_slice(&text_offset.to_le_bytes());
        img[IMAGE_SIZE_OFF..IMAGE_SIZE_OFF + 8].copy_from_slice(&image_size.to_le_bytes());
        img[IMAGE_FLAGS_OFF..IMAGE_FLAGS_OFF + 8].copy_from_slice(&flags.to_le_bytes());
        img[IMAGE_MAGIC_OFF..IMAGE_MAGIC_OFF + 4].copy_from_slice(&IMAGE_MAGIC.to_le_bytes());
        img
    }

    #[test]
    fn loads_image_at_text_offset_and_zeroes_tail_across_chunks() {
        let mem = make_ram(4 * 1024 * 1024);
        let text_offset = 0x8_0000u64; // 512 KiB
        let file_len = 70_000usize; // > COPY_BUF_SIZE
        let image_size = 150_000u64; // tail > COPY_BUF_SIZE

        let start = RAM_BASE.raw() + text_offset;
        let dirty = vec![0x5au8; image_size as usize + 2];
        mem.write(GuestAddress(start - 1), &dirty)
            .expect("pre-dirty");

        // Non-zero flags bits outside bit 0 (4K pages + place anywhere) must be accepted.
        let img = build_image(text_offset, image_size, 0x0a, file_len);
        let loaded = load_image_kernel(&mem, &mut Cursor::new(&img), RAM_BASE).expect("load");
        assert_eq!(
            loaded,
            LoadedKernel {
                entry: GuestAddress(start),
                start: GuestAddress(start),
                end: GuestAddress(start + image_size),
            }
        );

        let mut got_file = vec![0u8; file_len];
        mem.read(GuestAddress(start), &mut got_file)
            .expect("read file bytes");
        assert_eq!(got_file, img);

        let mut got_tail = vec![0xffu8; (image_size as usize) - file_len];
        mem.read(GuestAddress(start + file_len as u64), &mut got_tail)
            .expect("read tail");
        assert!(got_tail.iter().all(|&b| b == 0));

        for guard in [start - 1, start + image_size] {
            let mut b = [0u8; 1];
            mem.read(GuestAddress(guard), &mut b).expect("read guard");
            assert_eq!(b, [0x5a]);
        }

        // text_offset == 0 and file_len == image_size also succeed.
        let exact = build_image(0, 64, 0, 64);
        let loaded0 = load_image_kernel(&mem, &mut Cursor::new(&exact), RAM_BASE).expect("load 0");
        assert_eq!(
            loaded0,
            LoadedKernel {
                entry: RAM_BASE,
                start: RAM_BASE,
                end: GuestAddress(RAM_BASE.raw() + 64),
            }
        );
    }

    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
        }
    }

    impl Seek for FailingReader {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            match pos {
                SeekFrom::End(0) => Ok(64),
                SeekFrom::Start(0) => Ok(0),
                _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "bad seek")),
            }
        }
    }

    #[test]
    fn refusals_leave_guest_ram_untouched() {
        let mem = make_ram(4 * 1024 * 1024);
        let sentinel = vec![0xa5u8; 0x1000];
        let sentinel_addr = RAM_BASE;
        let sentinel_off = GuestAddress(RAM_BASE.raw() + 0x8_0000);
        mem.write(sentinel_addr, &sentinel).expect("sentinel 0");
        mem.write(sentinel_off, &sentinel).expect("sentinel 512k");

        let check_untouched = || {
            let mut got0 = vec![0u8; sentinel.len()];
            let mut got1 = vec![0u8; sentinel.len()];
            mem.read(sentinel_addr, &mut got0).expect("read 0");
            mem.read(sentinel_off, &mut got1).expect("read 512k");
            assert_eq!(got0, sentinel);
            assert_eq!(got1, sentinel);
        };

        // Misaligned ram_base.
        let valid = build_image(0, 0x1000, 0, 64);
        assert_eq!(
            load_image_kernel(
                &mem,
                &mut Cursor::new(&valid),
                GuestAddress(RAM_BASE.raw() + 0x1000)
            ),
            Err(Error::ImageBaseNotAligned {
                base: RAM_BASE.raw() + 0x1000,
                align: IMAGE_BASE_ALIGN,
            })
        );
        check_untouched();

        // Short or empty header.
        assert_eq!(
            load_image_kernel(&mem, &mut Cursor::new(Vec::<u8>::new()), RAM_BASE),
            Err(Error::ImageTruncated)
        );
        assert_eq!(
            load_image_kernel(&mem, &mut Cursor::new(vec![0u8; 63]), RAM_BASE),
            Err(Error::ImageTruncated)
        );
        check_untouched();

        // Unreadable header.
        assert_eq!(
            load_image_kernel(&mem, &mut FailingReader, RAM_BASE),
            Err(Error::Io(io::ErrorKind::PermissionDenied))
        );
        check_untouched();

        // Wrong magic.
        let mut bad_magic = build_image(0, 0x1000, 0, 64);
        bad_magic[IMAGE_MAGIC_OFF] ^= 0xff;
        assert_eq!(
            load_image_kernel(&mem, &mut Cursor::new(&bad_magic), RAM_BASE),
            Err(Error::ImageBadMagic)
        );
        check_untouched();

        // Big-endian kernel (flags bit 0 set).
        let big_endian = build_image(0, 0x1000, 0x0b, 64);
        assert_eq!(
            load_image_kernel(&mem, &mut Cursor::new(&big_endian), RAM_BASE),
            Err(Error::ImageBigEndian)
        );
        check_untouched();

        // image_size == 0.
        let zero_size = build_image(0x8_0000, 0, 0, 64);
        assert_eq!(
            load_image_kernel(&mem, &mut Cursor::new(&zero_size), RAM_BASE),
            Err(Error::ImageZeroSize)
        );
        check_untouched();

        // file_len > image_size.
        let file_too_big = build_image(0, 128, 0, 256);
        assert_eq!(
            load_image_kernel(&mem, &mut Cursor::new(&file_too_big), RAM_BASE),
            Err(Error::ImageFileExceedsImageSize {
                file_len: 256,
                image_size: 128,
            })
        );
        check_untouched();

        // text_offset >= 2 MiB.
        let big_offset = build_image(IMAGE_BASE_ALIGN, 0x1000, 0, 64);
        assert_eq!(
            load_image_kernel(&mem, &mut Cursor::new(&big_offset), RAM_BASE),
            Err(Error::ImageTextOffsetTooLarge {
                text_offset: IMAGE_BASE_ALIGN,
                limit: IMAGE_BASE_ALIGN,
            })
        );
        check_untouched();

        // Arithmetic overflow on start + image_size.
        let high_aligned = GuestAddress(!(IMAGE_BASE_ALIGN - 1));
        let overflow_img = build_image(0x10_0000, 0x20_0000, 0, 64);
        assert_eq!(
            load_image_kernel(&mem, &mut Cursor::new(&overflow_img), high_aligned),
            Err(Error::AddressOverflow {
                addr: high_aligned.raw() + 0x10_0000,
                len: 0x20_0000,
            })
        );
        check_untouched();

        // [start, start + image_size) outside guest RAM.
        let too_large = build_image(0x8_0000, 4 * 1024 * 1024, 0, 64);
        assert_eq!(
            load_image_kernel(&mem, &mut Cursor::new(&too_large), RAM_BASE),
            Err(Error::OutOfRange {
                addr: RAM_BASE.raw() + 0x8_0000,
                len: 4 * 1024 * 1024,
            })
        );
        check_untouched();
    }
}
