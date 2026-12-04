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
        Err(Error::KernelOutsideRam {
            kernel_start: high_aligned.raw() + 0x10_0000,
            kernel_end: u64::MAX,
        })
    );
    check_untouched();

    // [start, start + image_size) outside guest RAM.
    let too_large = build_image(0x8_0000, 4 * 1024 * 1024, 0, 64);
    assert_eq!(
        load_image_kernel(&mem, &mut Cursor::new(&too_large), RAM_BASE),
        Err(Error::KernelOutsideRam {
            kernel_start: RAM_BASE.raw() + 0x8_0000,
            kernel_end: RAM_BASE.raw() + 0x8_0000 + 4 * 1024 * 1024,
        })
    );
    check_untouched();
}
