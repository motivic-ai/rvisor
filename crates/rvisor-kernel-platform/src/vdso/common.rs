//! Shared ELF64 vDSO (`linux-vdso.so.1`) image builder and installation helpers
//! used by both [`super::arm64`] and [`super::x86_64`].

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, ET_DYN, EV_CURRENT, PF_R, PF_X, PT_DYNAMIC, PT_LOAD,
};
use rvisor_kernel_core::{
    ExtentRun, GuestRange, Host, HostError, HostRegion, MapSource, Platform, Prot, SpaceId,
};

use super::{VDSO_PAGE_SIZE, VdsoInstallError, VvarError, VvarUpdater, elf_sysv_hash};

// ============================================================================
// Shared ELF64 ET_DYN vDSO layout and ABI constants
// ============================================================================

pub(super) const EHDR_OFF: usize = 0x000;
pub(super) const EHDR_SIZE: usize = 64;

pub(super) const PHDR_OFF: usize = 0x040;
pub(super) const PHDR_SIZE: usize = 56;
pub(super) const PHDR_COUNT: usize = 2; // PT_LOAD, PT_DYNAMIC

pub(super) const DYNSYM_ENTSIZE: usize = 24;
pub(super) const VERDEF_SIZE: usize = 56; // 2 * (20-byte Verdef + 8-byte Verdaux)

pub(super) const DYNAMIC_COUNT: usize = 11;
pub(super) const DYNAMIC_ENTSIZE: usize = 16;
pub(super) const DYNAMIC_SIZE: usize = DYNAMIC_COUNT * DYNAMIC_ENTSIZE; // 176 bytes

pub(super) const SHSTRTAB_BYTES: &[u8] =
    b"\0.hash\0.dynsym\0.dynstr\0.gnu.version\0.gnu.version_d\0.dynamic\0.text\0.shstrtab\0";
pub(super) const SHSTRTAB_SIZE: usize = SHSTRTAB_BYTES.len(); // 76 bytes

pub(super) const SHNAME_HASH: u32 = 1;
pub(super) const SHNAME_DYNSYM: u32 = 7;
pub(super) const SHNAME_DYNSTR: u32 = 15;
pub(super) const SHNAME_VERSYM: u32 = 23;
pub(super) const SHNAME_VERDEF: u32 = 36;
pub(super) const SHNAME_DYNAMIC: u32 = 51;
pub(super) const SHNAME_TEXT: u32 = 60;
pub(super) const SHNAME_SHSTRTAB: u32 = 66;

pub(super) const SHDR_SIZE: usize = 64;
pub(super) const SHDR_COUNT: usize = 9;

// Dynamic table tags and flags.
pub(super) const DT_NULL: u64 = 0;
pub(super) const DT_HASH: u64 = 4;
pub(super) const DT_STRTAB: u64 = 5;
pub(super) const DT_SYMTAB: u64 = 6;
pub(super) const DT_STRSZ: u64 = 10;
pub(super) const DT_SYMENT: u64 = 11;
pub(super) const DT_SONAME: u64 = 14;
pub(super) const DT_FLAGS: u64 = 30;
pub(super) const DT_VERSYM: u64 = 0x6FFF_FFF0;
pub(super) const DT_VERDEF: u64 = 0x6FFF_FFFC;
pub(super) const DT_VERDEFNUM: u64 = 0x6FFF_FFFD;
pub(super) const DF_SYMBOLIC: u64 = 0x2;

// Section header types and flags.
pub(super) const SHT_PROGBITS: u32 = 1;
pub(super) const SHT_STRTAB: u32 = 3;
pub(super) const SHT_HASH: u32 = 5;
pub(super) const SHT_DYNAMIC: u32 = 6;
pub(super) const SHT_DYNSYM: u32 = 11;
pub(super) const SHT_GNU_VERDEF: u32 = 0x6FFF_FFFD;
pub(super) const SHT_GNU_VERSYM: u32 = 0x6FFF_FFFF;

pub(super) const SHF_ALLOC: u64 = 0x2;
pub(super) const SHF_EXECINSTR: u64 = 0x4;

// Section indices, symbol bindings/types, and version flags.
pub(super) const SHN_UNDEF: u16 = 0;
pub(super) const SHN_ABS: u16 = 0xFFF1;
pub(super) const SHNDX_TEXT: u16 = 7;

pub(super) const STB_GLOBAL: u8 = 1;
pub(super) const STB_WEAK: u8 = 2;
pub(super) const STT_OBJECT: u8 = 1;
pub(super) const STT_FUNC: u8 = 2;
pub(super) const VER_FLG_BASE: u16 = 1;

const _: () = {
    assert!(EHDR_OFF + EHDR_SIZE == PHDR_OFF);
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_HASH, b".hash");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_DYNSYM, b".dynsym");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_DYNSTR, b".dynstr");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_VERSYM, b".gnu.version");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_VERDEF, b".gnu.version_d");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_DYNAMIC, b".dynamic");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_TEXT, b".text");
    assert_cstr_at(SHSTRTAB_BYTES, SHNAME_SHSTRTAB, b".shstrtab");
};

// ============================================================================
// Const ELF binary writers and string-table validators
// ============================================================================

#[inline]
pub(super) const fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
pub(super) const fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    let b = v.to_le_bytes();
    buf[off] = b[0];
    buf[off + 1] = b[1];
}

#[inline]
pub(super) const fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    let b = v.to_le_bytes();
    buf[off] = b[0];
    buf[off + 1] = b[1];
    buf[off + 2] = b[2];
    buf[off + 3] = b[3];
}

#[inline]
pub(super) const fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    let b = v.to_le_bytes();
    buf[off] = b[0];
    buf[off + 1] = b[1];
    buf[off + 2] = b[2];
    buf[off + 3] = b[3];
    buf[off + 4] = b[4];
    buf[off + 5] = b[5];
    buf[off + 6] = b[6];
    buf[off + 7] = b[7];
}

#[inline]
pub(super) const fn copy_bytes(buf: &mut [u8], off: usize, src: &[u8]) {
    let mut i = 0;
    while i < src.len() {
        buf[off + i] = src[i];
        i += 1;
    }
}

pub(super) const fn assert_cstr_at(table: &[u8], off: u32, expected: &[u8]) {
    let start = off as usize;
    assert!(start > 0 && table[start - 1] == 0);
    let mut i = 0;
    while i < expected.len() {
        assert!(table[start + i] == expected[i]);
        i += 1;
    }
    assert!(table[start + expected.len()] == 0);
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) const fn put_phdr(
    buf: &mut [u8],
    index: usize,
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
) {
    let off = PHDR_OFF + index * PHDR_SIZE;
    put_u32(buf, off, p_type);
    put_u32(buf, off + 4, p_flags);
    put_u64(buf, off + 8, p_offset);
    put_u64(buf, off + 16, p_vaddr);
    put_u64(buf, off + 24, p_vaddr); // p_paddr == p_vaddr
    put_u64(buf, off + 32, p_filesz);
    put_u64(buf, off + 40, p_memsz);
    put_u64(buf, off + 48, p_align);
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) const fn put_sym(
    buf: &mut [u8],
    dynsym_off: usize,
    index: usize,
    st_name: u32,
    st_info: u8,
    st_shndx: u16,
    st_value: u64,
    st_size: u64,
) {
    let off = dynsym_off + index * DYNSYM_ENTSIZE;
    put_u32(buf, off, st_name);
    buf[off + 4] = st_info;
    buf[off + 5] = 0; // STV_DEFAULT
    put_u16(buf, off + 6, st_shndx);
    put_u64(buf, off + 8, st_value);
    put_u64(buf, off + 16, st_size);
}

#[inline]
pub(super) const fn put_dyn(buf: &mut [u8], dynamic_off: usize, index: usize, tag: u64, val: u64) {
    let off = dynamic_off + index * DYNAMIC_ENTSIZE;
    put_u64(buf, off, tag);
    put_u64(buf, off + 8, val);
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) const fn put_shdr(
    buf: &mut [u8],
    shdr_off: usize,
    index: usize,
    sh_name: u32,
    sh_type: u32,
    sh_flags: u64,
    sh_addr: u64,
    sh_offset: u64,
    sh_size: u64,
    sh_link: u32,
    sh_info: u32,
    sh_addralign: u64,
    sh_entsize: u64,
) {
    let off = shdr_off + index * SHDR_SIZE;
    put_u32(buf, off, sh_name);
    put_u32(buf, off + 4, sh_type);
    put_u64(buf, off + 8, sh_flags);
    put_u64(buf, off + 16, sh_addr);
    put_u64(buf, off + 24, sh_offset);
    put_u64(buf, off + 32, sh_size);
    put_u32(buf, off + 40, sh_link);
    put_u32(buf, off + 44, sh_info);
    put_u64(buf, off + 48, sh_addralign);
    put_u64(buf, off + 56, sh_entsize);
}

// ============================================================================
// Parameterized const ELF64 ET_DYN vDSO image builder
// ============================================================================

/// Exported vDSO function symbol descriptor for [`VdsoElfSpec`].
pub(super) struct VdsoSymSpec {
    pub name: &'static str,
    pub str_off: u32,
    pub bind: u8,
    pub text_off: usize,
    pub size: usize,
}

/// Architecture-specific parameters for [`build_vdso_elf64_image`].
pub(super) struct VdsoElfSpec<'a> {
    pub e_machine: u16,
    pub hash_off: usize,
    pub hash_nbucket: usize,
    pub dynsym_off: usize,
    pub dynstr_off: usize,
    pub versym_off: usize,
    pub verdef_off: usize,
    pub dynamic_off: usize,
    pub text_off: usize,
    pub shstrtab_off: usize,
    pub shdr_off: usize,
    pub soname: &'static str,
    pub version: &'static str,
    pub str_off_soname: u32,
    pub str_off_ver: u32,
    pub dynstr_bytes: &'a [u8],
    pub symbols: &'a [VdsoSymSpec],
    pub text_bytes: &'a [u8],
}

/// Compile-time validation of section non-overlap, page bounds, and `.dynstr` entries.
pub(super) const fn validate_vdso_elf_spec(spec: &VdsoElfSpec<'_>) {
    let dynsym_count = 2 + spec.symbols.len();
    let hash_size = (2 + spec.hash_nbucket + dynsym_count) * 4;
    let dynsym_size = dynsym_count * DYNSYM_ENTSIZE;
    let dynstr_size = spec.dynstr_bytes.len();
    let versym_size = dynsym_count * 2;
    let text_len = spec.text_bytes.len();

    assert!(spec.hash_nbucket > 0);
    assert!(PHDR_OFF + PHDR_COUNT * PHDR_SIZE <= spec.hash_off);
    assert!(spec.hash_off + hash_size <= spec.dynsym_off);
    assert!(spec.dynsym_off + dynsym_size <= spec.dynstr_off);
    assert!(spec.dynstr_off + dynstr_size <= spec.versym_off);
    assert!(spec.versym_off + versym_size <= spec.verdef_off);
    assert!(spec.verdef_off + VERDEF_SIZE <= spec.dynamic_off);
    assert!(spec.dynamic_off + DYNAMIC_SIZE <= spec.text_off);
    assert!(spec.text_off + text_len <= spec.shstrtab_off);
    assert!(spec.shstrtab_off + SHSTRTAB_SIZE <= spec.shdr_off);
    assert!(spec.shdr_off + SHDR_COUNT * SHDR_SIZE <= VDSO_PAGE_SIZE);

    assert_cstr_at(
        spec.dynstr_bytes,
        spec.str_off_soname,
        spec.soname.as_bytes(),
    );
    assert_cstr_at(spec.dynstr_bytes, spec.str_off_ver, spec.version.as_bytes());
    let mut i = 0;
    while i < spec.symbols.len() {
        let sym = &spec.symbols[i];
        assert_cstr_at(spec.dynstr_bytes, sym.str_off, sym.name.as_bytes());
        assert!(sym.text_off + sym.size <= text_len);
        i += 1;
    }
}

/// Build a complete 4 KiB Linux vDSO (`linux-vdso.so.1`) ELF64 `ET_DYN` image
/// from `spec`. Deterministic and zero-dependency across all host platforms.
pub(super) const fn build_vdso_elf64_image(spec: &VdsoElfSpec<'_>) -> [u8; VDSO_PAGE_SIZE] {
    validate_vdso_elf_spec(spec);

    let dynsym_count = 2 + spec.symbols.len();
    let hash_size = (2 + spec.hash_nbucket + dynsym_count) * 4;
    let dynsym_size = dynsym_count * DYNSYM_ENTSIZE;
    let dynstr_size = spec.dynstr_bytes.len();
    let versym_size = dynsym_count * 2;
    let text_len = spec.text_bytes.len();

    let mut img = [0u8; VDSO_PAGE_SIZE];

    // 1. Elf64_Ehdr (0x000..0x040)
    copy_bytes(&mut img, EHDR_OFF, &ELF_MAGIC);
    img[4] = ELFCLASS64;
    img[5] = ELFDATA2LSB;
    img[6] = EV_CURRENT;
    img[7] = 0; // ELFOSABI_NONE (System V)
    put_u16(&mut img, 16, ET_DYN);
    put_u16(&mut img, 18, spec.e_machine);
    put_u32(&mut img, 20, EV_CURRENT as u32);
    put_u64(&mut img, 24, 0); // e_entry
    put_u64(&mut img, 32, PHDR_OFF as u64);
    put_u64(&mut img, 40, spec.shdr_off as u64);
    put_u32(&mut img, 48, 0); // e_flags
    put_u16(&mut img, 52, EHDR_SIZE as u16);
    put_u16(&mut img, 54, PHDR_SIZE as u16);
    put_u16(&mut img, 56, PHDR_COUNT as u16);
    put_u16(&mut img, 58, SHDR_SIZE as u16);
    put_u16(&mut img, 60, SHDR_COUNT as u16);
    put_u16(&mut img, 62, 8); // e_shstrndx = .shstrtab

    // 2. Program headers (0x040..0x0B0)
    put_phdr(
        &mut img,
        0,
        PT_LOAD,
        PF_R | PF_X,
        0,
        0,
        VDSO_PAGE_SIZE as u64,
        VDSO_PAGE_SIZE as u64,
        VDSO_PAGE_SIZE as u64,
    );
    put_phdr(
        &mut img,
        1,
        PT_DYNAMIC,
        PF_R,
        spec.dynamic_off as u64,
        spec.dynamic_off as u64,
        DYNAMIC_SIZE as u64,
        DYNAMIC_SIZE as u64,
        8,
    );

    // 3. SysV ELF `.hash` table
    put_u32(&mut img, spec.hash_off, spec.hash_nbucket as u32);
    put_u32(&mut img, spec.hash_off + 4, dynsym_count as u32);
    let buckets_off = spec.hash_off + 8;
    let chains_off = buckets_off + spec.hash_nbucket * 4;

    // Insert index 1 (version symbol)
    let ver_bucket = (elf_sysv_hash(spec.version.as_bytes()) as usize) % spec.hash_nbucket;
    let prev = get_u32(&img, buckets_off + ver_bucket * 4);
    put_u32(&mut img, chains_off + 4, prev);
    put_u32(&mut img, buckets_off + ver_bucket * 4, 1);

    // Insert indices 2..dynsym_count (exported function symbols)
    let mut si = 0usize;
    while si < spec.symbols.len() {
        let sym_idx = 2 + si;
        let b = (elf_sysv_hash(spec.symbols[si].name.as_bytes()) as usize) % spec.hash_nbucket;
        let prev = get_u32(&img, buckets_off + b * 4);
        put_u32(&mut img, chains_off + sym_idx * 4, prev);
        put_u32(&mut img, buckets_off + b * 4, sym_idx as u32);
        si += 1;
    }

    // 4. `.dynsym`
    // Entry 0: STN_UNDEF (already zeroed)
    put_sym(
        &mut img,
        spec.dynsym_off,
        1,
        spec.str_off_ver,
        (STB_GLOBAL << 4) | STT_OBJECT,
        SHN_ABS,
        0,
        0,
    );
    let mut si = 0usize;
    while si < spec.symbols.len() {
        let sym = &spec.symbols[si];
        put_sym(
            &mut img,
            spec.dynsym_off,
            2 + si,
            sym.str_off,
            (sym.bind << 4) | STT_FUNC,
            SHNDX_TEXT,
            (spec.text_off + sym.text_off) as u64,
            sym.size as u64,
        );
        si += 1;
    }

    // 5. `.dynstr`
    copy_bytes(&mut img, spec.dynstr_off, spec.dynstr_bytes);

    // 6. `.gnu.version`: index 0 = local (0), indices 1..dynsym_count = version ndx 2
    put_u16(&mut img, spec.versym_off, 0);
    let mut vi = 1usize;
    while vi < dynsym_count {
        put_u16(&mut img, spec.versym_off + vi * 2, 2);
        vi += 1;
    }

    // 7. `.gnu.version_d`: base soname (ndx 1) + version tag (ndx 2)
    put_u16(&mut img, spec.verdef_off, 1); // vd_version
    put_u16(&mut img, spec.verdef_off + 2, VER_FLG_BASE); // vd_flags
    put_u16(&mut img, spec.verdef_off + 4, 1); // vd_ndx
    put_u16(&mut img, spec.verdef_off + 6, 1); // vd_cnt
    put_u32(
        &mut img,
        spec.verdef_off + 8,
        elf_sysv_hash(spec.soname.as_bytes()),
    ); // vd_hash
    put_u32(&mut img, spec.verdef_off + 12, 20); // vd_aux
    put_u32(&mut img, spec.verdef_off + 16, 28); // vd_next
    put_u32(&mut img, spec.verdef_off + 20, spec.str_off_soname); // vda_name
    put_u32(&mut img, spec.verdef_off + 24, 0); // vda_next

    let vd1 = spec.verdef_off + 28;
    put_u16(&mut img, vd1, 1); // vd_version
    put_u16(&mut img, vd1 + 2, 0); // vd_flags
    put_u16(&mut img, vd1 + 4, 2); // vd_ndx
    put_u16(&mut img, vd1 + 6, 1); // vd_cnt
    put_u32(&mut img, vd1 + 8, elf_sysv_hash(spec.version.as_bytes())); // vd_hash
    put_u32(&mut img, vd1 + 12, 20); // vd_aux
    put_u32(&mut img, vd1 + 16, 0); // vd_next
    put_u32(&mut img, vd1 + 20, spec.str_off_ver); // vda_name
    put_u32(&mut img, vd1 + 24, 0); // vda_next

    // 8. `.dynamic`
    put_dyn(
        &mut img,
        spec.dynamic_off,
        0,
        DT_SONAME,
        spec.str_off_soname as u64,
    );
    put_dyn(&mut img, spec.dynamic_off, 1, DT_HASH, spec.hash_off as u64);
    put_dyn(
        &mut img,
        spec.dynamic_off,
        2,
        DT_STRTAB,
        spec.dynstr_off as u64,
    );
    put_dyn(
        &mut img,
        spec.dynamic_off,
        3,
        DT_SYMTAB,
        spec.dynsym_off as u64,
    );
    put_dyn(&mut img, spec.dynamic_off, 4, DT_STRSZ, dynstr_size as u64);
    put_dyn(
        &mut img,
        spec.dynamic_off,
        5,
        DT_SYMENT,
        DYNSYM_ENTSIZE as u64,
    );
    put_dyn(
        &mut img,
        spec.dynamic_off,
        6,
        DT_VERSYM,
        spec.versym_off as u64,
    );
    put_dyn(
        &mut img,
        spec.dynamic_off,
        7,
        DT_VERDEF,
        spec.verdef_off as u64,
    );
    put_dyn(&mut img, spec.dynamic_off, 8, DT_VERDEFNUM, 2);
    put_dyn(&mut img, spec.dynamic_off, 9, DT_FLAGS, DF_SYMBOLIC);
    put_dyn(&mut img, spec.dynamic_off, 10, DT_NULL, 0);

    // 9. `.text`
    copy_bytes(&mut img, spec.text_off, spec.text_bytes);

    // 10. `.shstrtab`
    copy_bytes(&mut img, spec.shstrtab_off, SHSTRTAB_BYTES);

    // 11. Section headers
    // [0] NULL (already zeroed)
    put_shdr(
        &mut img,
        spec.shdr_off,
        1,
        SHNAME_HASH,
        SHT_HASH,
        SHF_ALLOC,
        spec.hash_off as u64,
        spec.hash_off as u64,
        hash_size as u64,
        2, // .dynsym
        0,
        4,
        4,
    );
    put_shdr(
        &mut img,
        spec.shdr_off,
        2,
        SHNAME_DYNSYM,
        SHT_DYNSYM,
        SHF_ALLOC,
        spec.dynsym_off as u64,
        spec.dynsym_off as u64,
        dynsym_size as u64,
        3, // .dynstr
        1, // first non-local symbol index
        8,
        DYNSYM_ENTSIZE as u64,
    );
    put_shdr(
        &mut img,
        spec.shdr_off,
        3,
        SHNAME_DYNSTR,
        SHT_STRTAB,
        SHF_ALLOC,
        spec.dynstr_off as u64,
        spec.dynstr_off as u64,
        dynstr_size as u64,
        0,
        0,
        1,
        0,
    );
    put_shdr(
        &mut img,
        spec.shdr_off,
        4,
        SHNAME_VERSYM,
        SHT_GNU_VERSYM,
        SHF_ALLOC,
        spec.versym_off as u64,
        spec.versym_off as u64,
        versym_size as u64,
        2, // .dynsym
        0,
        2,
        2,
    );
    put_shdr(
        &mut img,
        spec.shdr_off,
        5,
        SHNAME_VERDEF,
        SHT_GNU_VERDEF,
        SHF_ALLOC,
        spec.verdef_off as u64,
        spec.verdef_off as u64,
        VERDEF_SIZE as u64,
        3, // .dynstr
        2, // number of version definitions
        8,
        0,
    );
    put_shdr(
        &mut img,
        spec.shdr_off,
        6,
        SHNAME_DYNAMIC,
        SHT_DYNAMIC,
        SHF_ALLOC,
        spec.dynamic_off as u64,
        spec.dynamic_off as u64,
        DYNAMIC_SIZE as u64,
        3, // .dynstr
        0,
        8,
        DYNAMIC_ENTSIZE as u64,
    );
    put_shdr(
        &mut img,
        spec.shdr_off,
        7,
        SHNAME_TEXT,
        SHT_PROGBITS,
        SHF_ALLOC | SHF_EXECINSTR,
        spec.text_off as u64,
        spec.text_off as u64,
        text_len as u64,
        0,
        0,
        16,
        0,
    );
    put_shdr(
        &mut img,
        spec.shdr_off,
        8,
        SHNAME_SHSTRTAB,
        SHT_STRTAB,
        0,
        0,
        spec.shstrtab_off as u64,
        SHSTRTAB_SIZE as u64,
        0,
        0,
        1,
        0,
    );

    img
}

// ============================================================================
// Shared Platform Installation Helper
// ============================================================================

/// Shared backing handles and warden-side [`VvarUpdater`] wrapped by
/// [`super::arm64::InstalledArm64Vdso`] and [`super::x86_64::InstalledX86_64Vdso`].
pub(super) struct InstalledVdsoInner {
    pub vvar_region: HostRegion,
    pub vdso_region: HostRegion,
    pub updater: VvarUpdater,
}

impl InstalledVdsoInner {
    pub fn uninstall<H: Host + ?Sized, P: Platform + ?Sized>(
        self,
        host: &H,
        platform: &P,
        space: SpaceId,
        vvar_page: u64,
        vdso_page: u64,
    ) -> Result<(), VdsoInstallError> {
        let Self {
            vvar_region,
            vdso_region,
            updater: _,
        } = self;
        let u1 = platform.unmap(space, GuestRange::new(vdso_page, VDSO_PAGE_SIZE as u64));
        let u2 = platform.unmap(space, GuestRange::new(vvar_page, VDSO_PAGE_SIZE as u64));
        let r1 = host.release_region(vvar_region.id);
        let r2 = host.release_region(vdso_region.id);
        u1?;
        u2?;
        r1?;
        r2?;
        Ok(())
    }

    pub fn release(self, host: &dyn Host) -> Result<(), HostError> {
        let Self {
            vvar_region,
            vdso_region,
            updater: _,
        } = self;
        let r1 = host.release_region(vvar_region.id);
        let r2 = host.release_region(vdso_region.id);
        r1.and(r2)
    }
}

/// Allocate and map `vvar` (RO at `vvar_page`) and `vdso` (RX at `vdso_page`) into
/// `space`, running `calibrate` before mapping and cleaning up all resources on error.
///
/// # Safety
/// Same lifetime and exclusive-writer invariants as [`super::arm64::install_arm64_vdso`]
/// and [`super::x86_64::install_x86_64_vdso`].
pub(super) unsafe fn install_vdso_common<H: Host, P: Platform + ?Sized>(
    host: &H,
    platform: &P,
    space: SpaceId,
    vvar_page: u64,
    vdso_page: u64,
    image: &[u8; VDSO_PAGE_SIZE],
    calibrate: impl FnOnce(&mut VvarUpdater) -> Result<(), VvarError>,
) -> Result<InstalledVdsoInner, VdsoInstallError> {
    let vvar_region = host.alloc_backing(VDSO_PAGE_SIZE)?;
    let vdso_region = match host.alloc_backing(VDSO_PAGE_SIZE) {
        Ok(r) => r,
        Err(e) => {
            let _ = host.release_region(vvar_region.id);
            return Err(e.into());
        }
    };

    if vdso_region.base == 0 {
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(VvarError::NullBase.into());
    }
    if vdso_region.len < VDSO_PAGE_SIZE {
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(VvarError::RegionTooSmall.into());
    }

    // SAFETY: `vdso_region.base` was checked non-null and `vdso_region.len >= VDSO_PAGE_SIZE`,
    // pointing to freshly allocated RW memory owned by `host`.
    unsafe {
        core::ptr::copy_nonoverlapping(image.as_ptr(), vdso_region.base as *mut u8, VDSO_PAGE_SIZE);
    }

    // SAFETY: Caller guarantees `host` outlives the returned handle and `vvar_region` is
    // not released or aliased while it is alive.
    let mut updater = match unsafe { VvarUpdater::from_host_region(&vvar_region) } {
        Ok(u) => u,
        Err(e) => {
            let _ = host.release_region(vvar_region.id);
            let _ = host.release_region(vdso_region.id);
            return Err(e.into());
        }
    };

    if let Err(e) = calibrate(&mut updater) {
        let _ = updater;
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(e.into());
    }

    if let Err(e) = platform.map(
        space,
        GuestRange::new(vvar_page, VDSO_PAGE_SIZE as u64),
        MapSource::Extents(ExtentRun {
            region: vvar_region.id,
            offset: 0,
            len: VDSO_PAGE_SIZE as u64,
        }),
        Prot::READ,
    ) {
        let _ = updater;
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(e.into());
    }

    if let Err(e) = platform.map(
        space,
        GuestRange::new(vdso_page, VDSO_PAGE_SIZE as u64),
        MapSource::Extents(ExtentRun {
            region: vdso_region.id,
            offset: 0,
            len: VDSO_PAGE_SIZE as u64,
        }),
        Prot::READ.union(Prot::EXEC),
    ) {
        let _ = platform.unmap(space, GuestRange::new(vvar_page, VDSO_PAGE_SIZE as u64));
        let _ = updater;
        let _ = host.release_region(vvar_region.id);
        let _ = host.release_region(vdso_region.id);
        return Err(e.into());
    }

    Ok(InstalledVdsoInner {
        vvar_region,
        vdso_region,
        updater,
    })
}

#[cfg(test)]
#[path = "common_test.rs"]
mod tests;
