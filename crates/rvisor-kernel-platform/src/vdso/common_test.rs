use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, EM_X86_64, ET_DYN, EV_CURRENT,
};

use super::*;
use crate::vdso::{arm64, lookup_vdso_soname, lookup_vdso_symbol, x86_64};

fn read_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u64(buf: &[u8], off: usize) -> u64 {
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

fn read_cstr(table: &[u8], off: usize) -> &str {
    let tail = &table[off..];
    let nul = tail.iter().position(|&b| b == 0).expect("NUL terminator");
    core::str::from_utf8(&tail[..nul]).expect("UTF-8 cstr")
}

fn assert_common_elf_structure(
    img: &[u8; VDSO_PAGE_SIZE],
    expected_machine: u16,
    expected_soname: &str,
    expected_version: &str,
    expected_syms: &[(&str, u8)],
) {
    assert_eq!(&img[0..4], &ELF_MAGIC);
    assert_eq!(img[4], ELFCLASS64);
    assert_eq!(img[5], ELFDATA2LSB);
    assert_eq!(img[6], EV_CURRENT);
    assert_eq!(read_u16(img, 16), ET_DYN);
    assert_eq!(read_u16(img, 18), expected_machine);
    assert_eq!(read_u16(img, 56), PHDR_COUNT as u16);
    assert_eq!(read_u16(img, 60), SHDR_COUNT as u16);
    assert_eq!(read_u16(img, 62), 8);

    assert_eq!(lookup_vdso_soname(img), Some(expected_soname));
    // Version tag must NOT resolve as a callable function symbol.
    assert_eq!(lookup_vdso_symbol(img, expected_version), None);

    // Verify all 9 section headers and their `.shstrtab` names.
    let shoff = read_u64(img, 40) as usize;
    let shstr_hdr = shoff + 8 * SHDR_SIZE;
    let shstr_off = read_u64(img, shstr_hdr + 24) as usize;
    let shstr_size = read_u64(img, shstr_hdr + 32) as usize;
    let shstrtab = &img[shstr_off..shstr_off + shstr_size];

    let expected_sections = [
        (1, ".hash", SHT_HASH),
        (2, ".dynsym", SHT_DYNSYM),
        (3, ".dynstr", SHT_STRTAB),
        (4, ".gnu.version", SHT_GNU_VERSYM),
        (5, ".gnu.version_d", SHT_GNU_VERDEF),
        (6, ".dynamic", SHT_DYNAMIC),
        (7, ".text", SHT_PROGBITS),
        (8, ".shstrtab", SHT_STRTAB),
    ];
    for (idx, name, shtype) in expected_sections {
        let hdr = shoff + idx * SHDR_SIZE;
        let sh_name = get_u32(img, hdr) as usize;
        let sh_type = get_u32(img, hdr + 4);
        assert_eq!(read_cstr(shstrtab, sh_name), name);
        assert_eq!(sh_type, shtype);
    }

    // Verify `.dynsym`, `.gnu.version`, and `.gnu.version_d`.
    let dynsym_hdr = shoff + 2 * SHDR_SIZE;
    let dynsym_off = read_u64(img, dynsym_hdr + 24) as usize;
    let dynsym_size = read_u64(img, dynsym_hdr + 32) as usize;
    let dynsym_count = dynsym_size / DYNSYM_ENTSIZE;
    assert_eq!(dynsym_count, 2 + expected_syms.len());

    let dynstr_hdr = shoff + 3 * SHDR_SIZE;
    let dynstr_off = read_u64(img, dynstr_hdr + 24) as usize;
    let dynstr_size = read_u64(img, dynstr_hdr + 32) as usize;
    let dynstr = &img[dynstr_off..dynstr_off + dynstr_size];

    let versym_hdr = shoff + 4 * SHDR_SIZE;
    let versym_off = read_u64(img, versym_hdr + 24) as usize;
    assert_eq!(read_u16(img, versym_off), 0);

    // Entry 1: absolute version tag symbol.
    let ver_sym_name = get_u32(img, dynsym_off + DYNSYM_ENTSIZE) as usize;
    assert_eq!(read_cstr(dynstr, ver_sym_name), expected_version);
    assert_eq!(read_u16(img, versym_off + 2), 2);

    // Entries 2..: exported function symbols must match `.dynsym` and `.hash` lookup.
    for (i, &(sym_name, expected_bind)) in expected_syms.iter().enumerate() {
        let idx = 2 + i;
        let sym_off = dynsym_off + idx * DYNSYM_ENTSIZE;
        let st_name = get_u32(img, sym_off) as usize;
        let st_info = img[sym_off + 4];
        let st_shndx = read_u16(img, sym_off + 6);
        let st_value = read_u64(img, sym_off + 8);
        let st_size = read_u64(img, sym_off + 16);

        assert_eq!(read_cstr(dynstr, st_name), sym_name);
        assert_eq!(st_info >> 4, expected_bind);
        assert_eq!(st_info & 0x0F, STT_FUNC);
        assert_eq!(st_shndx, SHNDX_TEXT);
        assert!(st_size > 0);
        assert_eq!(read_u16(img, versym_off + idx * 2), 2);
        assert_eq!(lookup_vdso_symbol(img, sym_name), Some(st_value));
    }

    // Verify `.gnu.version_d` hashes and string names.
    let verdef_hdr = shoff + 5 * SHDR_SIZE;
    let verdef_off = read_u64(img, verdef_hdr + 24) as usize;
    assert_eq!(
        get_u32(img, verdef_off + 8),
        elf_sysv_hash(expected_soname.as_bytes())
    );
    assert_eq!(
        read_cstr(dynstr, get_u32(img, verdef_off + 20) as usize),
        expected_soname
    );
    let vd1 = verdef_off + 28;
    assert_eq!(
        get_u32(img, vd1 + 8),
        elf_sysv_hash(expected_version.as_bytes())
    );
    assert_eq!(
        read_cstr(dynstr, get_u32(img, vd1 + 20) as usize),
        expected_version
    );
}

#[test]
fn arm64_and_x86_64_vdso_images_parse_cleanly() {
    let arm64_img = arm64::build_arm64_vdso_image();
    assert_common_elf_structure(
        &arm64_img,
        EM_AARCH64,
        arm64::ARM64_VDSO_SONAME,
        arm64::ARM64_VDSO_VERSION,
        &[
            (arm64::SYM_RT_SIGRETURN, STB_GLOBAL),
            (arm64::SYM_CLOCK_GETTIME, STB_GLOBAL),
            (arm64::SYM_CLOCK_GETRES, STB_GLOBAL),
            (arm64::SYM_GETTIMEOFDAY, STB_GLOBAL),
        ],
    );

    let x86_64_img = x86_64::build_x86_64_vdso_image();
    assert_common_elf_structure(
        &x86_64_img,
        EM_X86_64,
        x86_64::X86_64_VDSO_SONAME,
        x86_64::X86_64_VDSO_VERSION,
        &[
            (x86_64::SYM_VDSO_CLOCK_GETTIME, STB_GLOBAL),
            (x86_64::SYM_CLOCK_GETTIME, STB_WEAK),
            (x86_64::SYM_VDSO_GETTIMEOFDAY, STB_GLOBAL),
            (x86_64::SYM_GETTIMEOFDAY, STB_WEAK),
            (x86_64::SYM_VDSO_TIME, STB_GLOBAL),
            (x86_64::SYM_TIME, STB_WEAK),
            (x86_64::SYM_VDSO_CLOCK_GETRES, STB_GLOBAL),
            (x86_64::SYM_CLOCK_GETRES, STB_WEAK),
        ],
    );
}
