use super::*;
use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

const PT_NOTE: u32 = 4; // /usr/include/elf.h:721
const LOWEST: GuestAddress = GuestAddress(0x10_0000);

fn alloc_ram(bytes: usize) -> Arc<GuestRam> {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(bytes).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    host.release_region(region.id).expect("release_region");
    Arc::new(ram)
}

fn make_mem(bytes: usize) -> GuestMemory {
    GuestMemory::new([(GuestAddress(0), alloc_ram(bytes))]).expect("GuestMemory::new")
}

struct TestPhdr {
    p_type: u32,
    p_offset: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
}

fn build_elf(entry: u64, phdrs: &[TestPhdr], payload_at_offset: &[(usize, &[u8])]) -> Vec<u8> {
    let phoff = ELF64_EHDR_SIZE as u64;
    let mut min_len = ELF64_EHDR_SIZE + phdrs.len() * usize::from(ELF64_PHDR_SIZE);
    for &(off, data) in payload_at_offset {
        min_len = min_len.max(off + data.len());
    }
    let mut img = vec![0u8; min_len];
    img[0..4].copy_from_slice(&ELF_MAGIC);
    img[EI_CLASS] = ELFCLASS64;
    img[EI_DATA] = ELFDATA2LSB;
    img[6] = 1; // EV_CURRENT
    img[EHDR_TYPE_OFF..EHDR_TYPE_OFF + 2].copy_from_slice(&ET_EXEC.to_le_bytes());
    img[EHDR_MACHINE_OFF..EHDR_MACHINE_OFF + 2].copy_from_slice(&EM_X86_64.to_le_bytes());
    img[20..24].copy_from_slice(&1u32.to_le_bytes());
    img[EHDR_ENTRY_OFF..EHDR_ENTRY_OFF + 8].copy_from_slice(&entry.to_le_bytes());
    img[EHDR_PHOFF_OFF..EHDR_PHOFF_OFF + 8].copy_from_slice(&phoff.to_le_bytes());
    img[52..54].copy_from_slice(&(ELF64_EHDR_SIZE as u16).to_le_bytes());
    img[EHDR_PHENTSIZE_OFF..EHDR_PHENTSIZE_OFF + 2].copy_from_slice(&ELF64_PHDR_SIZE.to_le_bytes());
    img[EHDR_PHNUM_OFF..EHDR_PHNUM_OFF + 2].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());

    for (i, p) in phdrs.iter().enumerate() {
        let base = ELF64_EHDR_SIZE + i * usize::from(ELF64_PHDR_SIZE);
        img[base + PHDR_TYPE_OFF..base + PHDR_TYPE_OFF + 4]
            .copy_from_slice(&p.p_type.to_le_bytes());
        img[base + PHDR_OFFSET_OFF..base + PHDR_OFFSET_OFF + 8]
            .copy_from_slice(&p.p_offset.to_le_bytes());
        img[base + 16..base + 24].copy_from_slice(&p.p_paddr.to_le_bytes());
        img[base + PHDR_PADDR_OFF..base + PHDR_PADDR_OFF + 8]
            .copy_from_slice(&p.p_paddr.to_le_bytes());
        img[base + PHDR_FILESZ_OFF..base + PHDR_FILESZ_OFF + 8]
            .copy_from_slice(&p.p_filesz.to_le_bytes());
        img[base + PHDR_MEMSZ_OFF..base + PHDR_MEMSZ_OFF + 8]
            .copy_from_slice(&p.p_memsz.to_le_bytes());
    }

    for &(off, data) in payload_at_offset {
        img[off..off + data.len()].copy_from_slice(data);
    }
    img
}

fn minimal_valid_elf() -> Vec<u8> {
    let data = b"vivid-kernel-bytes";
    let off = 0x200usize;
    build_elf(
        0x10_0000,
        &[
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: off as u64,
                p_paddr: 0x10_0000,
                p_filesz: data.len() as u64,
                p_memsz: 0x1000,
            },
            TestPhdr {
                p_type: PT_NOTE,
                p_offset: 0,
                p_paddr: 0x0,
                p_filesz: 16,
                p_memsz: 16,
            },
        ],
        &[(off, data)],
    )
}

#[test]
fn minimal_elf_loads_bytes_and_zero_fills_bss() {
    let mem = make_mem(2 * 1024 * 1024);
    // Pre-fill target area with non-zero bytes so BSS zero-fill is observed.
    let dirty = vec![0x5au8; 0x3_0000];
    mem.write(GuestAddress(0x10_0000), &dirty).expect("dirty");

    // Exercise both copy (> 64 KiB) and zero-fill (> 64 KiB) across buffer chunks.
    let payload: Vec<u8> = (0..70_000usize).map(|i| (i & 0xff) as u8).collect();
    let file_off = 0x200usize;
    let memsz = 150_000u64;
    let img = build_elf(
        0x10_0100,
        &[
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: file_off as u64,
                p_paddr: 0x10_0000,
                p_filesz: payload.len() as u64,
                p_memsz: memsz,
            },
            TestPhdr {
                p_type: PT_NOTE,
                p_offset: 0,
                p_paddr: 0x100, // below lowest, must be ignored
                p_filesz: 16,
                p_memsz: 16,
            },
        ],
        &[(file_off, &payload)],
    );

    let loaded =
        load_elf_kernel(&mem, &mut Cursor::new(img), LOWEST, EM_X86_64).expect("load_elf_kernel");
    assert_eq!(
        loaded,
        LoadedKernel {
            entry: GuestAddress(0x10_0100),
            start: GuestAddress(0x10_0000),
            end: GuestAddress(0x10_0000 + memsz),
        }
    );

    let mut got_payload = vec![0u8; payload.len()];
    mem.read(GuestAddress(0x10_0000), &mut got_payload)
        .expect("read payload");
    assert_eq!(got_payload, payload);

    let bss_len = (memsz as usize) - payload.len();
    let mut got_bss = vec![0xffu8; bss_len];
    mem.read(GuestAddress(0x10_0000 + payload.len() as u64), &mut got_bss)
        .expect("read bss");
    assert!(got_bss.iter().all(|&b| b == 0));
}

#[test]
fn refuses_short_and_truncated_files() {
    let mem = make_mem(2 * 1024 * 1024);

    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(Vec::<u8>::new()), LOWEST, EM_X86_64),
        Err(Error::ElfTruncated)
    );
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(vec![0u8; 63]), LOWEST, EM_X86_64),
        Err(Error::ElfTruncated)
    );

    // Truncate right in the middle of the program-header table.
    let mut img = minimal_valid_elf();
    img.truncate(ELF64_EHDR_SIZE + 20);
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(img), LOWEST, EM_X86_64),
        Err(Error::ElfTruncated)
    );
}

#[test]
fn refuses_wrong_magic_class_endianness_type_machine() {
    let mem = make_mem(2 * 1024 * 1024);

    let mut bad_magic = minimal_valid_elf();
    bad_magic[0] = 0x00;
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(bad_magic), LOWEST, EM_X86_64),
        Err(Error::ElfBadMagic)
    );

    let mut bad_class = minimal_valid_elf();
    bad_class[EI_CLASS] = 1; // ELFCLASS32
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(bad_class), LOWEST, EM_X86_64),
        Err(Error::ElfUnsupportedClass(1))
    );

    let mut bad_endian = minimal_valid_elf();
    bad_endian[EI_DATA] = 2; // ELFDATA2MSB
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(bad_endian), LOWEST, EM_X86_64),
        Err(Error::ElfUnsupportedEndianness(2))
    );

    let mut bad_type = minimal_valid_elf();
    bad_type[EHDR_TYPE_OFF..EHDR_TYPE_OFF + 2].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(bad_type), LOWEST, EM_X86_64),
        Err(Error::ElfUnsupportedType(3))
    );

    let bad_machine = minimal_valid_elf();
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(bad_machine), LOWEST, EM_AARCH64),
        Err(Error::ElfUnsupportedMachine {
            expected: EM_AARCH64,
            actual: EM_X86_64,
        })
    );
}

#[test]
fn refuses_bad_phentsize_and_too_many_program_headers() {
    let mem = make_mem(2 * 1024 * 1024);

    let mut bad_phentsize = minimal_valid_elf();
    bad_phentsize[EHDR_PHENTSIZE_OFF..EHDR_PHENTSIZE_OFF + 2].copy_from_slice(&32u16.to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(bad_phentsize), LOWEST, EM_X86_64),
        Err(Error::ElfInvalidProgramHeaderSize(32))
    );

    let mut too_many = minimal_valid_elf();
    too_many[EHDR_PHNUM_OFF..EHDR_PHNUM_OFF + 2]
        .copy_from_slice(&(MAX_PROGRAM_HEADERS + 1).to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(too_many), LOWEST, EM_X86_64),
        Err(Error::ElfTooManyProgramHeaders {
            count: MAX_PROGRAM_HEADERS + 1,
            max: MAX_PROGRAM_HEADERS,
        })
    );
}

#[test]
fn refuses_filesz_exceeding_memsz() {
    let mem = make_mem(2 * 1024 * 1024);
    let mut img = minimal_valid_elf();
    let ph0 = ELF64_EHDR_SIZE;
    img[ph0 + PHDR_FILESZ_OFF..ph0 + PHDR_FILESZ_OFF + 8].copy_from_slice(&0x2000u64.to_le_bytes());
    img[ph0 + PHDR_MEMSZ_OFF..ph0 + PHDR_MEMSZ_OFF + 8].copy_from_slice(&0x1000u64.to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(img), LOWEST, EM_X86_64),
        Err(Error::ElfFileSizeExceedsMemSize {
            filesz: 0x2000,
            memsz: 0x1000,
        })
    );
}

#[test]
fn refuses_offset_and_address_arithmetic_overflows() {
    let mem = make_mem(2 * 1024 * 1024);

    // e_phoff + ph_table_bytes overflow
    let mut phoff_ovf = minimal_valid_elf();
    phoff_ovf[EHDR_PHOFF_OFF..EHDR_PHOFF_OFF + 8].copy_from_slice(&(u64::MAX - 8).to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(phoff_ovf), LOWEST, EM_X86_64),
        Err(Error::ElfArithmeticOverflow)
    );

    // p_offset + p_filesz overflow
    let mut file_ovf = minimal_valid_elf();
    let ph0 = ELF64_EHDR_SIZE;
    file_ovf[ph0 + PHDR_OFFSET_OFF..ph0 + PHDR_OFFSET_OFF + 8]
        .copy_from_slice(&(u64::MAX - 4).to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(file_ovf), LOWEST, EM_X86_64),
        Err(Error::ElfArithmeticOverflow)
    );

    // p_paddr + p_memsz overflow
    let mut mem_ovf = minimal_valid_elf();
    mem_ovf[ph0 + PHDR_PADDR_OFF..ph0 + PHDR_PADDR_OFF + 8]
        .copy_from_slice(&(u64::MAX - 0x100).to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(mem_ovf), LOWEST, EM_X86_64),
        Err(Error::ElfArithmeticOverflow)
    );
}

#[test]
fn refuses_file_content_beyond_end_of_file() {
    let mem = make_mem(2 * 1024 * 1024);
    let mut img = minimal_valid_elf();
    let file_len = img.len() as u64;
    let ph0 = ELF64_EHDR_SIZE;
    img[ph0 + PHDR_FILESZ_OFF..ph0 + PHDR_FILESZ_OFF + 8].copy_from_slice(&0x800u64.to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(img), LOWEST, EM_X86_64),
        Err(Error::ElfSegmentOutOfFileBounds {
            offset: 0x200,
            size: 0x800,
            file_len,
        })
    );
}

#[test]
fn refuses_segment_outside_or_spanning_ram_regions() {
    // Two adjacent 1 MiB regions: [0x10_0000, 0x20_0000) and [0x20_0000, 0x30_0000).
    let mem = GuestMemory::new([
        (GuestAddress(0x10_0000), alloc_ram(0x10_0000)),
        (GuestAddress(0x20_0000), alloc_ram(0x10_0000)),
    ])
    .expect("GuestMemory::new");

    // Segment past end of RAM.
    let mut past_ram = minimal_valid_elf();
    let ph0 = ELF64_EHDR_SIZE;
    past_ram[ph0 + PHDR_PADDR_OFF..ph0 + PHDR_PADDR_OFF + 8]
        .copy_from_slice(&0x30_0000u64.to_le_bytes());
    past_ram[EHDR_ENTRY_OFF..EHDR_ENTRY_OFF + 8].copy_from_slice(&0x30_0000u64.to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(past_ram), LOWEST, EM_X86_64),
        Err(Error::KernelOutsideRam {
            kernel_start: 0x30_0000,
            kernel_end: 0x30_1000,
        })
    );

    // Segment spanning across two adjacent RAM regions.
    let mut spanning = minimal_valid_elf();
    spanning[ph0 + PHDR_PADDR_OFF..ph0 + PHDR_PADDR_OFF + 8]
        .copy_from_slice(&0x1f_f800u64.to_le_bytes());
    spanning[EHDR_ENTRY_OFF..EHDR_ENTRY_OFF + 8].copy_from_slice(&0x1f_f800u64.to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(spanning), LOWEST, EM_X86_64),
        Err(Error::KernelOutsideRam {
            kernel_start: 0x1f_f800,
            kernel_end: 0x20_0800,
        })
    );
}

#[test]
fn refuses_segment_below_lowest() {
    let mem = make_mem(2 * 1024 * 1024);
    let mut img = minimal_valid_elf();
    let ph0 = ELF64_EHDR_SIZE;
    img[ph0 + PHDR_PADDR_OFF..ph0 + PHDR_PADDR_OFF + 8]
        .copy_from_slice(&0x0f_f000u64.to_le_bytes());
    img[EHDR_ENTRY_OFF..EHDR_ENTRY_OFF + 8].copy_from_slice(&0x0f_f000u64.to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(img), LOWEST, EM_X86_64),
        Err(Error::ElfSegmentBelowLowest {
            paddr: 0x0f_f000,
            lowest: LOWEST.raw(),
        })
    );
}

#[test]
fn refuses_overlapping_segments() {
    let mem = make_mem(2 * 1024 * 1024);
    let img = build_elf(
        0x10_0000,
        &[
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0x200,
                p_paddr: 0x10_0000,
                p_filesz: 4,
                p_memsz: 0x2000,
            },
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0x200,
                p_paddr: 0x10_1800,
                p_filesz: 4,
                p_memsz: 0x1000,
            },
        ],
        &[(0x200, b"abcd")],
    );
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(img), LOWEST, EM_X86_64),
        Err(Error::ElfOverlappingSegments)
    );
}

#[test]
fn refuses_no_pt_load_segments() {
    let mem = make_mem(2 * 1024 * 1024);

    let zero_ph = build_elf(0x10_0000, &[], &[]);
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(zero_ph), LOWEST, EM_X86_64),
        Err(Error::ElfNoLoadSegments)
    );

    let note_only = build_elf(
        0x10_0000,
        &[TestPhdr {
            p_type: PT_NOTE,
            p_offset: 0x100,
            p_paddr: 0x10_0000,
            p_filesz: 4,
            p_memsz: 4,
        }],
        &[(0x100, b"note")],
    );
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(note_only), LOWEST, EM_X86_64),
        Err(Error::ElfNoLoadSegments)
    );
}

#[test]
fn refuses_entry_outside_loaded_segments() {
    let mem = make_mem(2 * 1024 * 1024);

    let mut entry_at_end = minimal_valid_elf();
    entry_at_end[EHDR_ENTRY_OFF..EHDR_ENTRY_OFF + 8].copy_from_slice(&0x10_1000u64.to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(entry_at_end), LOWEST, EM_X86_64),
        Err(Error::ElfEntryOutsideSegments { entry: 0x10_1000 })
    );

    let mut entry_below = minimal_valid_elf();
    entry_below[EHDR_ENTRY_OFF..EHDR_ENTRY_OFF + 8].copy_from_slice(&0x0f_ffffu64.to_le_bytes());
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(entry_below), LOWEST, EM_X86_64),
        Err(Error::ElfEntryOutsideSegments { entry: 0x0f_ffff })
    );
}

#[test]
fn refused_second_segment_leaves_guest_memory_unchanged() {
    let mem = make_mem(2 * 1024 * 1024);
    let sentinel = vec![0xaau8; 0x4000];
    mem.write(GuestAddress(0x10_0000), &sentinel)
        .expect("write sentinel");

    let img = build_elf(
        0x10_0000,
        &[
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0x200,
                p_paddr: 0x10_0000,
                p_filesz: 16,
                p_memsz: 0x1000,
            },
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0x200,
                p_paddr: 0x40_0000, // outside 2 MiB RAM
                p_filesz: 16,
                p_memsz: 0x1000,
            },
        ],
        &[(0x200, &[0x11u8; 16])],
    );

    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(img), LOWEST, EM_X86_64),
        Err(Error::KernelOutsideRam {
            kernel_start: 0x40_0000,
            kernel_end: 0x40_1000,
        })
    );

    let mut after = vec![0u8; sentinel.len()];
    mem.read(GuestAddress(0x10_0000), &mut after)
        .expect("read back");
    assert_eq!(after, sentinel);
}

#[test]
fn skips_empty_pt_load_segments() {
    let mem = make_mem(4 * 1024 * 1024);

    // One real segment flanked by empty PT_LOAD segments below and above it.
    let img = build_elf(
        0x20_0000,
        &[
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0,
                p_paddr: 0x10_0000,
                p_filesz: 0,
                p_memsz: 0,
            },
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0x200,
                p_paddr: 0x20_0000,
                p_filesz: 4,
                p_memsz: 0x1000,
            },
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0,
                p_paddr: 0x35_0000,
                p_filesz: 0,
                p_memsz: 0,
            },
        ],
        &[(0x200, b"kern")],
    );
    let loaded = load_elf_kernel(&mem, &mut Cursor::new(img), LOWEST, EM_X86_64)
        .expect("load_elf_kernel with empty segments");
    assert_eq!(
        loaded,
        LoadedKernel {
            entry: GuestAddress(0x20_0000),
            start: GuestAddress(0x20_0000),
            end: GuestAddress(0x20_1000),
        }
    );

    // Image with only empty PT_LOAD segments has no load segments.
    let empty_only = build_elf(
        0x20_0000,
        &[
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0,
                p_paddr: 0x10_0000,
                p_filesz: 0,
                p_memsz: 0,
            },
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0,
                p_paddr: 0x20_0000,
                p_filesz: 0,
                p_memsz: 0,
            },
        ],
        &[],
    );
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(empty_only), LOWEST, EM_X86_64),
        Err(Error::ElfNoLoadSegments)
    );

    // Empty PT_LOAD segment with non-zero p_filesz is refused.
    let bad_filesz = build_elf(
        0x20_0000,
        &[
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0,
                p_paddr: 0x10_0000,
                p_filesz: 1,
                p_memsz: 0,
            },
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0x200,
                p_paddr: 0x20_0000,
                p_filesz: 4,
                p_memsz: 0x1000,
            },
        ],
        &[(0x200, b"kern")],
    );
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(bad_filesz), LOWEST, EM_X86_64),
        Err(Error::ElfFileSizeExceedsMemSize {
            filesz: 1,
            memsz: 0,
        })
    );

    // Empty PT_LOAD segment with p_offset past EOF is refused.
    let bad_offset = build_elf(
        0x20_0000,
        &[
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0x1_0000,
                p_paddr: 0x10_0000,
                p_filesz: 0,
                p_memsz: 0,
            },
            TestPhdr {
                p_type: PT_LOAD,
                p_offset: 0x200,
                p_paddr: 0x20_0000,
                p_filesz: 4,
                p_memsz: 0x1000,
            },
        ],
        &[(0x200, b"kern")],
    );
    let bad_offset_len = bad_offset.len() as u64;
    assert_eq!(
        load_elf_kernel(&mem, &mut Cursor::new(bad_offset), LOWEST, EM_X86_64),
        Err(Error::ElfSegmentOutOfFileBounds {
            offset: 0x1_0000,
            size: 0,
            file_len: bad_offset_len,
        })
    );
}

fn locate_fixture_vmlinux() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
        let dir = PathBuf::from(dir);
        let p = dir.join("vmlinux");
        // An arm64 fixture directory holds a flat `Image` and no ELF `vmlinux`.
        #[cfg(not(target_arch = "x86_64"))]
        if !p.is_file() && dir.join("Image").is_file() {
            return None;
        }
        assert!(
            p.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            p.display()
        );
        return Some(p);
    }
    let built =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid/vmlinux");
    built.is_file().then_some(built)
}

#[test]
fn loads_fixture_vmlinux_if_present() {
    let Some(path) = locate_fixture_vmlinux() else {
        eprintln!(
            "skipping fixture vmlinux test: no x86-64 `vmlinux` in RVISOR_VIVID_FIXTURE or \
             target/fixtures/x86_64-vivid"
        );
        return;
    };

    let mem = make_mem(256 * 1024 * 1024);
    let mut file = File::open(&path).expect("open fixture vmlinux");
    let loaded = load_elf_kernel(&mem, &mut file, LOWEST, EM_X86_64).expect("load fixture vmlinux");
    assert_eq!(loaded.entry, GuestAddress(0x100_0000));
    assert!(loaded.start >= LOWEST);
    assert!(loaded.end > loaded.start);

    // Re-parse the file's program headers independently and verify every PT_LOAD byte.
    file.seek(SeekFrom::Start(0)).expect("seek ehdr");
    let mut ehdr = [0u8; ELF64_EHDR_SIZE];
    file.read_exact(&mut ehdr).expect("read ehdr");
    let e_phoff = read_u64_le(&ehdr, EHDR_PHOFF_OFF).expect("e_phoff");
    let e_phnum = read_u16_le(&ehdr, EHDR_PHNUM_OFF).expect("e_phnum");
    let mut ph_buf = vec![0u8; usize::from(e_phnum) * usize::from(ELF64_PHDR_SIZE)];
    file.seek(SeekFrom::Start(e_phoff)).expect("seek phdrs");
    file.read_exact(&mut ph_buf).expect("read phdrs");

    let mut pt_load_count = 0usize;
    for i in 0..usize::from(e_phnum) {
        let off = i * usize::from(ELF64_PHDR_SIZE);
        let raw = &ph_buf[off..off + usize::from(ELF64_PHDR_SIZE)];
        if read_u32_le(raw, PHDR_TYPE_OFF).expect("p_type") != PT_LOAD {
            continue;
        }
        pt_load_count += 1;
        let p_offset = read_u64_le(raw, PHDR_OFFSET_OFF).expect("p_offset");
        let p_paddr = read_u64_le(raw, PHDR_PADDR_OFF).expect("p_paddr");
        let p_filesz = read_u64_le(raw, PHDR_FILESZ_OFF).expect("p_filesz");
        let p_memsz = read_u64_le(raw, PHDR_MEMSZ_OFF).expect("p_memsz");

        let mut expected = vec![0u8; usize::try_from(p_filesz).expect("filesz")];
        file.seek(SeekFrom::Start(p_offset)).expect("seek seg");
        file.read_exact(&mut expected).expect("read seg");

        let mut actual = vec![0u8; expected.len()];
        mem.read(GuestAddress(p_paddr), &mut actual)
            .expect("read guest seg");
        assert_eq!(actual, expected, "PT_LOAD segment at {p_paddr:#x} mismatch");

        if p_memsz > p_filesz {
            let bss_len = usize::try_from(p_memsz - p_filesz).expect("bss len");
            let mut bss = vec![0xffu8; bss_len];
            mem.read(GuestAddress(p_paddr + p_filesz), &mut bss)
                .expect("read guest bss");
            assert!(
                bss.iter().all(|&b| b == 0),
                "PT_LOAD BSS at {:#x} not zeroed",
                p_paddr + p_filesz
            );
        }
    }
    assert_eq!(pt_load_count, 4);
}
