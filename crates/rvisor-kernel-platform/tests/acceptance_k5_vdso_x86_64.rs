//! Acceptance tests and head-to-head benchmark for Package K5 (x86-64):
//! x86-64 Linux vDSO (`linux-vdso.so.1`) and seqlock-protected `vvar` data page.
//!
//! - Host-portable ELF64 and Rule H2 layout tests run on ALL architectures.
//! - Live guest execution tests run on Linux x86-64 (`cargo test -p rvisor-kernel-platform --test acceptance_k5_vdso_x86_64`).

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_X86_64, ET_DYN, EV_CURRENT, PF_R, PF_X, PT_DYNAMIC,
    PT_LOAD,
};
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_core::{GuestRange, PlatformError};
use rvisor_kernel_platform::ptrace::validate_guest_range;
use rvisor_kernel_platform::vdso::x86_64::{
    SYM_CLOCK_GETRES, SYM_CLOCK_GETTIME, SYM_GETTIMEOFDAY, SYM_TIME, SYM_VDSO_CLOCK_GETRES,
    SYM_VDSO_CLOCK_GETTIME, SYM_VDSO_GETTIMEOFDAY, SYM_VDSO_TIME, X86_64_VDSO_PAGE,
    X86_64_VDSO_SONAME, X86_64_VDSO_VERSION, X86_64_VVAR_PAGE, build_x86_64_vdso_image,
};
use rvisor_kernel_platform::vdso::{
    VDSO_PAGE_SIZE, elf_sysv_hash, lookup_vdso_soname, lookup_vdso_symbol, vdso_page_for_layout,
    vvar_page_for_layout,
};

// ============================================================================
// Cross-platform unit tests (macOS, Linux arm64, Linux x86-64)
// ============================================================================

#[test]
fn k5_x86_64_vdso_elf64_headers_dynamic_hash_and_symbol_resolution() {
    let img = build_x86_64_vdso_image();
    assert_eq!(img.len(), VDSO_PAGE_SIZE);

    let r_u16 = |off: usize| u16::from_le_bytes(img[off..off + 2].try_into().unwrap());
    let r_u32 = |off: usize| u32::from_le_bytes(img[off..off + 4].try_into().unwrap());
    let r_u64 = |off: usize| u64::from_le_bytes(img[off..off + 8].try_into().unwrap());

    // 1. Verify Elf64_Ehdr.
    assert_eq!(&img[0..4], &ELF_MAGIC);
    assert_eq!(img[4], ELFCLASS64);
    assert_eq!(img[5], ELFDATA2LSB);
    assert_eq!(img[6], EV_CURRENT);
    assert_eq!(r_u16(16), ET_DYN);
    assert_eq!(r_u16(18), EM_X86_64);
    let e_phoff = r_u64(32) as usize;
    assert_eq!(e_phoff, 64);
    assert_eq!(r_u16(52), 64);
    assert_eq!(r_u16(54), 56);
    assert_eq!(r_u16(56), 2);
    assert_eq!(r_u16(58), 64);
    assert_eq!(r_u16(60), 9);
    assert_eq!(r_u16(62), 8);

    // 2. Verify PT_LOAD (RX) and PT_DYNAMIC (R).
    let ph0 = e_phoff;
    let ph1 = ph0 + 56;
    assert_eq!(r_u32(ph0), PT_LOAD);
    assert_eq!(r_u32(ph0 + 4), PF_R | PF_X);
    assert_eq!(r_u64(ph0 + 32), VDSO_PAGE_SIZE as u64);
    assert_eq!(r_u32(ph1), PT_DYNAMIC);
    assert_eq!(r_u32(ph1 + 4), PF_R);

    let dyn_off = r_u64(ph1 + 8) as usize;
    let dyn_sz = r_u64(ph1 + 32) as usize;

    // 3. Verify DT_SONAME and GNU symbol versioning tags (DT_VERSYM, DT_VERDEF, DT_VERDEFNUM).
    assert_eq!(lookup_vdso_soname(&img), Some(X86_64_VDSO_SONAME));

    const DT_NULL: u64 = 0;
    const DT_STRTAB: u64 = 5;
    const DT_SYMTAB: u64 = 6;
    const DT_STRSZ: u64 = 10;
    const DT_VERSYM: u64 = 0x6FFF_FFF0;
    const DT_VERDEF: u64 = 0x6FFF_FFFC;
    const DT_VERDEFNUM: u64 = 0x6FFF_FFFD;
    const VER_FLG_BASE: u16 = 1;
    const STB_GLOBAL: u8 = 1;
    const STB_WEAK: u8 = 2;
    const STT_OBJECT: u8 = 1;
    const STT_FUNC: u8 = 2;
    const SHN_ABS: u16 = 0xFFF1;

    let mut strtab_off = None;
    let mut symtab_off = None;
    let mut strsz = None;
    let mut versym_off = None;
    let mut verdef_off = None;
    let mut verdefnum = None;

    for i in 0..(dyn_sz / 16) {
        let tag = r_u64(dyn_off + i * 16);
        let val = r_u64(dyn_off + i * 16 + 8);
        match tag {
            DT_NULL => break,
            DT_STRTAB => strtab_off = Some(val as usize),
            DT_SYMTAB => symtab_off = Some(val as usize),
            DT_STRSZ => strsz = Some(val as usize),
            DT_VERSYM => versym_off = Some(val as usize),
            DT_VERDEF => verdef_off = Some(val as usize),
            DT_VERDEFNUM => verdefnum = Some(val),
            _ => {}
        }
    }

    let strtab_off = strtab_off.expect("DT_STRTAB");
    let symtab_off = symtab_off.expect("DT_SYMTAB");
    let strsz = strsz.expect("DT_STRSZ");
    let versym_off = versym_off.expect("DT_VERSYM");
    let verdef_off = verdef_off.expect("DT_VERDEF");
    assert_eq!(verdefnum, Some(2), "DT_VERDEFNUM must be 2");

    let strtab = &img[strtab_off..strtab_off + strsz];
    let cstr_at = |off: usize| -> &str {
        let end = strtab[off..].iter().position(|&b| b == 0).unwrap();
        core::str::from_utf8(&strtab[off..off + end]).unwrap()
    };

    // `.gnu.version`: 10 entries = [0 (*local*), 2, 2, 2, 2, 2, 2, 2, 2, 2]
    let versyms: Vec<u16> = (0..10).map(|i| r_u16(versym_off + i * 2)).collect();
    assert_eq!(versyms, vec![0, 2, 2, 2, 2, 2, 2, 2, 2, 2]);

    // `.gnu.version_d`: Entry 0 (BASE "linux-vdso.so.1") + Entry 1 ("LINUX_2.6").
    let soname_hash = elf_sysv_hash(X86_64_VDSO_SONAME.as_bytes());
    let ver_hash = elf_sysv_hash(X86_64_VDSO_VERSION.as_bytes());
    assert_eq!(soname_hash, 0x0DEE_BFA1);

    assert_eq!(r_u16(verdef_off), 1); // vd_version
    assert_eq!(r_u16(verdef_off + 2), VER_FLG_BASE); // vd_flags
    assert_eq!(r_u16(verdef_off + 4), 1); // vd_ndx
    assert_eq!(r_u16(verdef_off + 6), 1); // vd_cnt
    assert_eq!(r_u32(verdef_off + 8), soname_hash); // vd_hash
    let vd0_aux = r_u32(verdef_off + 12) as usize;
    let vd0_next = r_u32(verdef_off + 16) as usize;
    assert_eq!(vd0_aux, 20);
    assert_eq!(vd0_next, 28);
    assert_eq!(
        cstr_at(r_u32(verdef_off + vd0_aux) as usize),
        X86_64_VDSO_SONAME
    );
    assert_eq!(r_u32(verdef_off + vd0_aux + 4), 0);

    let vd1 = verdef_off + vd0_next;
    assert_eq!(r_u16(vd1), 1); // vd_version
    assert_eq!(r_u16(vd1 + 2), 0); // vd_flags
    assert_eq!(r_u16(vd1 + 4), 2); // vd_ndx
    assert_eq!(r_u16(vd1 + 6), 1); // vd_cnt
    assert_eq!(r_u32(vd1 + 8), ver_hash); // vd_hash
    let vd1_aux = r_u32(vd1 + 12) as usize;
    assert_eq!(vd1_aux, 20);
    assert_eq!(r_u32(vd1 + 16), 0); // vd_next == 0 (end of list)
    assert_eq!(cstr_at(r_u32(vd1 + vd1_aux) as usize), X86_64_VDSO_VERSION);
    assert_eq!(r_u32(vd1 + vd1_aux + 4), 0);

    // 4. Verify `.dynsym` bindings: global `__vdso_*`, weak bare aliases, SHN_ABS `LINUX_2.6`.
    let expected_syms: &[(&str, u8, bool)] = &[
        (X86_64_VDSO_VERSION, (STB_GLOBAL << 4) | STT_OBJECT, true),
        (SYM_VDSO_CLOCK_GETTIME, (STB_GLOBAL << 4) | STT_FUNC, false),
        (SYM_CLOCK_GETTIME, (STB_WEAK << 4) | STT_FUNC, false),
        (SYM_VDSO_GETTIMEOFDAY, (STB_GLOBAL << 4) | STT_FUNC, false),
        (SYM_GETTIMEOFDAY, (STB_WEAK << 4) | STT_FUNC, false),
        (SYM_VDSO_TIME, (STB_GLOBAL << 4) | STT_FUNC, false),
        (SYM_TIME, (STB_WEAK << 4) | STT_FUNC, false),
        (SYM_VDSO_CLOCK_GETRES, (STB_GLOBAL << 4) | STT_FUNC, false),
        (SYM_CLOCK_GETRES, (STB_WEAK << 4) | STT_FUNC, false),
    ];
    for (i, &(name, info, is_abs)) in expected_syms.iter().enumerate() {
        let off = symtab_off + (i + 1) * 24;
        let st_name = r_u32(off) as usize;
        let st_info = img[off + 4];
        let st_shndx = r_u16(off + 6);
        assert_eq!(cstr_at(st_name), name);
        assert_eq!(st_info, info, "symbol {name} st_info mismatch");
        if is_abs {
            assert_eq!(st_shndx, SHN_ABS);
        } else {
            assert_eq!(
                st_shndx, 7,
                "symbol {name} should reside in .text (shndx 7)"
            );
        }
    }

    // 5. Resolve all 8 exported function symbols via SysV `.hash` / `.dynsym`.
    let vdso_gt = lookup_vdso_symbol(&img, SYM_VDSO_CLOCK_GETTIME).expect("__vdso_clock_gettime");
    let alias_gt = lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).expect("clock_gettime");
    let vdso_gtod = lookup_vdso_symbol(&img, SYM_VDSO_GETTIMEOFDAY).expect("__vdso_gettimeofday");
    let alias_gtod = lookup_vdso_symbol(&img, SYM_GETTIMEOFDAY).expect("gettimeofday");
    let vdso_time = lookup_vdso_symbol(&img, SYM_VDSO_TIME).expect("__vdso_time");
    let alias_time = lookup_vdso_symbol(&img, SYM_TIME).expect("time");
    let vdso_gr = lookup_vdso_symbol(&img, SYM_VDSO_CLOCK_GETRES).expect("__vdso_clock_getres");
    let alias_gr = lookup_vdso_symbol(&img, SYM_CLOCK_GETRES).expect("clock_getres");

    assert_eq!(vdso_gt, alias_gt);
    assert_eq!(vdso_gtod, alias_gtod);
    assert_eq!(vdso_time, alias_time);
    assert_eq!(vdso_gr, alias_gr);

    for off in [vdso_gt, vdso_gtod, vdso_time, vdso_gr] {
        assert_eq!(
            off % 16,
            0,
            "function offset {off:#x} should be 16-byte aligned"
        );
        assert!(off > 0 && (off as usize) < VDSO_PAGE_SIZE);
    }
    assert!(vdso_gt < vdso_gtod && vdso_gtod < vdso_time && vdso_time < vdso_gr);

    // 6. Non-function version tag, missing symbols, and malformed images cleanly return None.
    assert_eq!(
        lookup_vdso_symbol(&img, X86_64_VDSO_VERSION),
        None,
        "SHN_ABS STT_OBJECT version tag must not resolve as a callable vDSO symbol"
    );
    assert_eq!(lookup_vdso_symbol(&img, "__vdso_does_not_exist"), None);
    assert_eq!(lookup_vdso_symbol(&img, ""), None);
    assert_eq!(lookup_vdso_symbol(&img[..32], SYM_VDSO_CLOCK_GETTIME), None);

    let mut bad_magic = img;
    bad_magic[0] = 0;
    assert_eq!(lookup_vdso_symbol(&bad_magic, SYM_VDSO_CLOCK_GETTIME), None);

    let mut bad_type = img;
    bad_type[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    assert_eq!(lookup_vdso_symbol(&bad_type, SYM_VDSO_CLOCK_GETTIME), None);
}

#[test]
fn k5_x86_64_rule_h2_vdso_reserved_layout_and_range_validation() {
    assert_eq!(vvar_page_for_layout(&X86_64_LAYOUT), Some(X86_64_VVAR_PAGE));
    assert_eq!(vdso_page_for_layout(&X86_64_LAYOUT), Some(X86_64_VDSO_PAGE));
    assert_eq!(X86_64_VDSO_PAGE - X86_64_VVAR_PAGE, X86_64_LAYOUT.page_size);

    // Page 0 (sigreturn trampoline) is untouched and distinct from vvar & vdso.
    assert_eq!(
        X86_64_LAYOUT.sigreturn_trampoline_page,
        0x0000_7EFF_FFFF_0000
    );
    assert_eq!(X86_64_VVAR_PAGE, 0x0000_7EFF_FFFF_2000);
    assert_eq!(X86_64_VDSO_PAGE, 0x0000_7EFF_FFFF_3000);

    // Allowed fixed pages inside vdso_reserved: Page 0 (trampoline), Page 2 (vvar), Page 3 (vdso).
    assert_eq!(
        validate_guest_range(
            &X86_64_LAYOUT,
            GuestRange::new(X86_64_LAYOUT.sigreturn_trampoline_page, 4096)
        ),
        Ok(())
    );
    assert_eq!(
        validate_guest_range(&X86_64_LAYOUT, GuestRange::new(X86_64_VVAR_PAGE, 4096)),
        Ok(())
    );
    assert_eq!(
        validate_guest_range(&X86_64_LAYOUT, GuestRange::new(X86_64_VDSO_PAGE, 4096)),
        Ok(())
    );

    // Page 1 guard page MUST remain rejected.
    assert_eq!(
        validate_guest_range(
            &X86_64_LAYOUT,
            GuestRange::new(X86_64_LAYOUT.sigreturn_trampoline_page + 4096, 4096)
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Multi-page mapping combining vvar + vdso MUST be rejected (distinct RO vs RX VMAs).
    assert_eq!(
        validate_guest_range(&X86_64_LAYOUT, GuestRange::new(X86_64_VVAR_PAGE, 8192)),
        Err(PlatformError::InvalidAddress)
    );

    // Unallocated tail pages inside vdso_reserved (Pages 4..15) MUST be rejected.
    for page_idx in 4..16u64 {
        let addr = X86_64_LAYOUT.sigreturn_trampoline_page + page_idx * 4096;
        assert_eq!(
            validate_guest_range(&X86_64_LAYOUT, GuestRange::new(addr, 4096)),
            Err(PlatformError::InvalidAddress),
            "unallocated vdso_reserved page {page_idx} ({addr:#x}) must be rejected"
        );
    }

    // low_reserved and stub_reserved remain strictly rejected.
    assert_eq!(
        validate_guest_range(&X86_64_LAYOUT, GuestRange::new(0, 4096)),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        validate_guest_range(
            &X86_64_LAYOUT,
            GuestRange::new(X86_64_LAYOUT.stub_reserved.start, 4096)
        ),
        Err(PlatformError::InvalidAddress)
    );
}

// ============================================================================
// Live Linux x86-64 execution tests & head-to-head benchmark inside PtracePlatform
// ============================================================================

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_live_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::thread;
    use std::time::Instant;

    use rvisor_kernel_abi::time::{
        CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE, CLOCK_MONOTONIC_RAW,
        CLOCK_PROCESS_CPUTIME_ID, CLOCK_REALTIME, CLOCK_REALTIME_COARSE, Timespec,
    };
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::syscall::{
        SYS_CLOCK_GETRES, SYS_CLOCK_GETTIME, SYS_GETPID, SYS_GETTIMEOFDAY, SYS_TIME,
    };
    use rvisor_kernel_arch::x86_64::{CpuFeatures, FpState, Regs, X86_64};
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::vdso::x86_64::{
        calibrate_tsc_freq_hz, detect_tsc_freq_hz, has_invariant_tsc, install_x86_64_vdso, read_tsc,
    };
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    /// Bytes enough for any platform's `get_fp_state`.
    const FP_BUF: usize = 4096;

    /// `fp` as an image of `plat`'s FP layout: x87 and SSE from `fp`, the rest initial.
    fn fx_image<P: Platform + ?Sized>(plat: &P, fp: &FpState) -> Vec<u8> {
        rvisor_kernel_arch::x86_64::xsave_image(fp, None, plat.caps().fp_state.size as usize)
    }

    // Verified x86-64 guest harness sequences (assembled with GNU `as --64` + `objdump -d -r`, 0 relocs).

    // `mov rdx, rax; mov eax, 39 (SYS_getpid); syscall` — preserves all callee-saved regs and captures rax in rdx.
    const HARNESS_SENTINEL_CAPTURE_RDX: &[u8] =
        &[0x48, 0x89, 0xC2, 0xB8, 0x27, 0x00, 0x00, 0x00, 0x0F, 0x05];

    // `call r12; mov r15, rax; mov eax, 39 (SYS_getpid); syscall`
    const HARNESS_CALL_ONCE: &[u8] = &[
        0x41, 0xFF, 0xD4, 0x49, 0x89, 0xC7, 0xB8, 0x27, 0x00, 0x00, 0x00, 0x0F, 0x05,
    ];

    // `mov [rdi], rsi; mov eax, 39; syscall`
    const HARNESS_WRITE_RDI_RSI: &[u8] =
        &[0x48, 0x89, 0x37, 0xB8, 0x27, 0x00, 0x00, 0x00, 0x0F, 0x05];

    // Loop `rbx` times calling `r12` (`__vdso_clock_gettime(CLOCK_MONOTONIC, r13)`),
    // validating `rax == 0`, `tv_nsec < rbp (1e9)`, and `total_ns >= r14 (prev_ns)`,
    // incrementing `r15` on any error, then exiting via sentinel `SYS_getpid`.
    #[rustfmt::skip]
    const HARNESS_MONO_LOOP: &[u8] = &[
        0xBF, 0x01, 0x00, 0x00, 0x00, // mov  edi, 1 (CLOCK_MONOTONIC)
        0x4C, 0x89, 0xEE,             // mov  rsi, r13
        0x41, 0xFF, 0xD4,             // call r12
        0x48, 0x85, 0xC0,             // test rax, rax
        0x75, 0x1E,                   // jne  .Lerr
        0x49, 0x8B, 0x4D, 0x00,       // mov  rcx, [r13]
        0x49, 0x8B, 0x55, 0x08,       // mov  rdx, [r13 + 8]
        0x48, 0x39, 0xEA,             // cmp  rdx, rbp
        0x73, 0x11,                   // jae  .Lerr
        0x48, 0x0F, 0xAF, 0xCD,       // imul rcx, rbp
        0x48, 0x01, 0xD1,             // add  rcx, rdx
        0x4C, 0x39, 0xF1,             // cmp  rcx, r14
        0x72, 0x05,                   // jb   .Lerr
        0x49, 0x89, 0xCE,             // mov  r14, rcx
        0xEB, 0x03,                   // jmp  .Lnext
        0x49, 0xFF, 0xC7,             // inc  r15 (.Lerr)
        0x48, 0xFF, 0xCB,             // dec  rbx (.Lnext)
        0x75, 0xCA,                   // jne  .Lloop
        0xB8, 0x27, 0x00, 0x00, 0x00, // mov  eax, 39 (SYS_getpid)
        0x0F, 0x05,                   // syscall
    ];

    // Tight benchmark loop calling `r12` (`__vdso_clock_gettime(CLOCK_MONOTONIC, r13)`) `rbx` times.
    #[rustfmt::skip]
    const HARNESS_BENCH_VDSO_LOOP: &[u8] = &[
        0xBF, 0x01, 0x00, 0x00, 0x00, // mov  edi, 1
        0x4C, 0x89, 0xEE,             // mov  rsi, r13
        0x41, 0xFF, 0xD4,             // call r12
        0x48, 0xFF, 0xCB,             // dec  rbx
        0x75, 0xF0,                   // jne  .Lbloop
        0xB8, 0x27, 0x00, 0x00, 0x00, // mov  eax, 39
        0x0F, 0x05,                   // syscall
    ];

    // Tight trapping loop: `mov eax, 228 (SYS_clock_gettime); syscall; jmp -9`
    const HARNESS_BENCH_TRAP_LOOP: &[u8] = &[0xB8, 0xE4, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xEB, 0xF7];

    fn map_code(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        guest_addr: u64,
        bytes: &[u8],
    ) -> HostRegion {
        assert!(bytes.len() <= 4096);
        let region = host.alloc_backing(4096).expect("alloc code");
        // SAFETY: `region.base` points to 4096 writable bytes in the warden.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), region.base as *mut u8, bytes.len());
        }
        platform
            .map(
                space,
                GuestRange::new(guest_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: region.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code");
        region
    }

    fn map_page(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        guest_addr: u64,
        prot: Prot,
    ) -> HostRegion {
        let region = host.alloc_backing(4096).expect("alloc page");
        platform
            .map(
                space,
                GuestRange::new(guest_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: region.id,
                    offset: 0,
                    len: 4096,
                }),
                prot,
            )
            .expect("map page");
        region
    }

    fn read_timespec(region: &HostRegion, offset: usize) -> Timespec {
        // SAFETY: `region.base + offset` is an aligned 16-byte slot inside the RW host region.
        unsafe { ((region.base + offset) as *const Timespec).read_volatile() }
    }

    fn read_i64(region: &HostRegion, offset: usize) -> i64 {
        // SAFETY: `region.base + offset` is an aligned 8-byte slot inside the RW host region.
        unsafe { ((region.base + offset) as *const i64).read_volatile() }
    }

    #[test]
    fn k5_x86_64_live_clock_gettime_monotonic_10000_zero_traps() {
        let host = LinuxHost::new();
        assert!(
            has_invariant_tsc(),
            "test host must support invariant userspace TSC"
        );
        let t1 = read_tsc();
        let t2 = read_tsc();
        assert!(t2 >= t1, "TSC must be monotonic: {t1} -> {t2}");

        let cpuid_freq = detect_tsc_freq_hz();
        let freq_hz = calibrate_tsc_freq_hz(&host).expect("calibrate_tsc_freq_hz");
        assert!(
            (100_000_000..=20_000_000_000).contains(&freq_hz),
            "calibrated TSC frequency {freq_hz} Hz outside plausible range"
        );
        // Second call must hit the process-wide cache and return the exact same value.
        assert_eq!(calibrate_tsc_freq_hz(&host), Some(freq_hz));
        eprintln!("x86-64 TSC calibration: calibrated={freq_hz} Hz (cpuid_leaf15={cpuid_freq:?})");

        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(601),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we tear down via `vdso.uninstall`.
        let vdso =
            unsafe { install_x86_64_vdso(&host, &platform, space) }.expect("install_x86_64_vdso");
        assert_eq!(vdso.vvar_guest_addr(), X86_64_VVAR_PAGE);
        assert_eq!(vdso.vdso_guest_addr(), X86_64_VDSO_PAGE);
        assert_eq!(vdso.vvar_region().len, VDSO_PAGE_SIZE);
        assert_eq!(vdso.vdso_region().len, VDSO_PAGE_SIZE);
        assert!(vdso.updater().snapshot().is_calibrated());

        let img = build_x86_64_vdso_image();
        let gettime_off = lookup_vdso_symbol(&img, SYM_VDSO_CLOCK_GETTIME).unwrap();
        let gettime_addr = vdso.vdso_guest_addr() + gettime_off;

        let code_addr = 0x0000_0000_0050_0000u64;
        let fault_code_addr = 0x0000_0000_0051_0000u64;
        let data_addr = 0x0000_0000_0052_0000u64;
        let stack_addr = 0x0000_0000_0053_0000u64;

        let code = map_code(&host, &platform, space, code_addr, HARNESS_MONO_LOOP);
        let fault_code = map_code(
            &host,
            &platform,
            space,
            fault_code_addr,
            HARNESS_WRITE_RDI_RSI,
        );
        let data = map_page(
            &host,
            &platform,
            space,
            data_addr,
            Prot::READ.union(Prot::WRITE),
        );
        let stack = map_page(
            &host,
            &platform,
            space,
            stack_addr,
            Prot::READ.union(Prot::WRITE),
        );

        // 1. Verify `vvar` is strictly READ-ONLY to guest code (write must fault!).
        let mut fault_regs = X86_64::init_user_regs(fault_code_addr, stack_addr + 4096);
        fault_regs.rdi = X86_64_VVAR_PAGE;
        fault_regs.rsi = 0xDEAD_BEEF;
        assert_eq!(
            platform.run(vcpu, space, &mut fault_regs),
            Ok(Exit::Fault {
                addr: X86_64_VVAR_PAGE,
                access: Access::UNKNOWN,
            })
        );

        // 2. Run 10,000 guest `__vdso_clock_gettime(CLOCK_MONOTONIC, &ts)` calls in ONE run!
        let host_before_ns = host.monotonic_nanos();
        let mut regs = X86_64::init_user_regs(code_addr, stack_addr + 4096);
        regs.r12 = gettime_addr;
        regs.r13 = data_addr;
        regs.rbx = 10_000;
        regs.r14 = 0;
        regs.r15 = 0;
        regs.rbp = 1_000_000_000;

        let exit = platform.run(vcpu, space, &mut regs).expect("run");
        let host_after_ns = host.monotonic_nanos();

        // Exactly ONE sentinel syscall exit after all 10,000 vDSO calls -> ZERO traps!
        assert_eq!(exit, Exit::Syscall);
        assert_eq!(regs.orig_rax, SYS_GETPID);
        assert_eq!(regs.rbx, 0, "all 10,000 iterations must run");
        assert_eq!(
            regs.r15, 0,
            "zero non-zero returns, invalid tv_nsec, or backward jumps allowed"
        );

        let ts = read_timespec(&data, 0);
        assert!(ts.is_valid(), "invalid timespec: {ts:?}");
        let guest_final_ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
        assert_eq!(guest_final_ns, regs.r14);

        // Guest monotonic clock tracks host monotonic clock within a few milliseconds.
        let lower = host_before_ns.saturating_sub(10_000_000);
        let upper = host_after_ns.saturating_add(10_000_000);
        assert!(
            (lower..=upper).contains(&guest_final_ns),
            "guest monotonic {guest_final_ns} outside host window [{lower}, {upper}]"
        );

        // Exercise `InstalledX86_64Vdso::uninstall` on a live address space before dropping `space`.
        vdso.uninstall(&host, &platform, space)
            .expect("uninstall vdso");
        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(stack.id).unwrap();
        host.release_region(data.id).unwrap();
        host.release_region(fault_code.id).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    fn k5_x86_64_live_realtime_coarse_time_getres_gettimeofday_and_fallbacks() {
        let host = LinuxHost::new();
        assert!(has_invariant_tsc());
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(602),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we tear down via `vdso.release` after dropping `space`.
        let mut vdso =
            unsafe { install_x86_64_vdso(&host, &platform, space) }.expect("install_x86_64_vdso");
        let img = build_x86_64_vdso_image();
        let gettime_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_VDSO_CLOCK_GETTIME).unwrap();
        let gettime_alias_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).unwrap();
        assert_eq!(gettime_addr, gettime_alias_addr);
        let gtod_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_VDSO_GETTIMEOFDAY).unwrap();
        let time_addr = vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_VDSO_TIME).unwrap();
        let getres_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_VDSO_CLOCK_GETRES).unwrap();

        let code_addr = 0x0000_0000_0054_0000u64;
        let sentinel_addr = 0x0000_0000_0055_0000u64;
        let data_addr = 0x0000_0000_0056_0000u64;
        let stack_addr = 0x0000_0000_0057_0000u64;
        // Leave `0x0000_0000_0059_0000` completely UNMAPPED (guard page below `ro_ret_page_addr`)!
        let ro_ret_page_addr = 0x0000_0000_005A_0000u64;

        let code = map_code(&host, &platform, space, code_addr, HARNESS_CALL_ONCE);
        let sentinel = map_code(
            &host,
            &platform,
            space,
            sentinel_addr,
            HARNESS_SENTINEL_CAPTURE_RDX,
        );
        let data = map_page(
            &host,
            &platform,
            space,
            data_addr,
            Prot::READ.union(Prot::WRITE),
        );
        let stack = map_page(
            &host,
            &platform,
            space,
            stack_addr,
            Prot::READ.union(Prot::WRITE),
        );
        // Read-only return-address slot directly above an unmapped guard page:
        // proves vDSO never writes to stack and never touches the 128-byte red zone!
        let ro_ret_page = map_page(&host, &platform, space, ro_ret_page_addr, Prot::READ);
        // SAFETY: `ro_ret_page.base` is mapped RW in the warden (RO in the guest).
        unsafe {
            (ro_ret_page.base as *mut u64).write_volatile(sentinel_addr);
        }

        let call_vdso = |fn_addr: u64, rdi: u64, rsi: u64| -> (Exit, Regs) {
            let mut regs = X86_64::init_user_regs(code_addr, stack_addr + 4096);
            regs.r12 = fn_addr;
            regs.rdi = rdi;
            regs.rsi = rsi;
            let exit = platform.run(vcpu, space, &mut regs).expect("run");
            (exit, regs)
        };

        // 1. CLOCK_REALTIME & CLOCK_REALTIME_COARSE (zero-trap).
        for clk in [CLOCK_REALTIME, CLOCK_REALTIME_COARSE] {
            let h0 = host.realtime_nanos();
            let (exit, regs) = call_vdso(gettime_addr, clk as u64, data_addr);
            let h1 = host.realtime_nanos();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_GETPID, "must not trap syscall");
            assert_eq!(regs.r15, 0, "return value must be 0");
            let ts = read_timespec(&data, 0);
            assert!(ts.is_valid());
            let g_ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
            assert!(
                g_ns >= h0.saturating_sub(10_000_000) && g_ns <= h1.saturating_add(10_000_000),
                "clk={clk}: guest realtime {g_ns} vs host [{h0}, {h1}]"
            );
        }

        // 2. CLOCK_MONOTONIC_COARSE (zero-trap).
        {
            let h0 = host.monotonic_nanos();
            let (exit, regs) = call_vdso(gettime_addr, CLOCK_MONOTONIC_COARSE as u64, data_addr);
            let h1 = host.monotonic_nanos();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_GETPID);
            assert_eq!(regs.r15, 0);
            let ts = read_timespec(&data, 0);
            assert!(ts.is_valid());
            let g_ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
            assert!(g_ns >= h0.saturating_sub(10_000_000) && g_ns <= h1.saturating_add(10_000_000));
        }

        // 3. __vdso_clock_getres for REALTIME/MONOTONIC (1 ns), COARSE (1 ms), and NULL res.
        for (clk, expected_nsec) in [
            (CLOCK_REALTIME, 1i64),
            (CLOCK_MONOTONIC, 1i64),
            (CLOCK_REALTIME_COARSE, 1_000_000i64),
            (CLOCK_MONOTONIC_COARSE, 1_000_000i64),
        ] {
            let (exit, regs) = call_vdso(getres_addr, clk as u64, data_addr);
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_GETPID);
            assert_eq!(regs.r15, 0);
            let res = read_timespec(&data, 0);
            assert_eq!(res.tv_sec, 0);
            assert_eq!(res.tv_nsec, expected_nsec);
        }
        {
            let (exit, regs) = call_vdso(getres_addr, CLOCK_MONOTONIC as u64, 0);
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_GETPID);
            assert_eq!(regs.r15, 0);
        }

        // 4. __vdso_gettimeofday combinations: (tv, tz), (tv, NULL), (NULL, tz), (NULL, NULL).
        {
            let tz_addr = data_addr + 32;
            unsafe {
                ((data.base + 32) as *mut [i32; 2]).write_volatile([42, 99]);
            }
            let h0_us = host.realtime_nanos() / 1_000;
            let (exit, regs) = call_vdso(gtod_addr, data_addr, tz_addr);
            let h1_us = host.realtime_nanos() / 1_000;
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_GETPID);
            assert_eq!(regs.r15, 0);

            let tv = read_timespec(&data, 0); // same 2x i64 layout as struct timeval
            assert!(tv.tv_sec > 1_500_000_000);
            assert!(tv.tv_nsec >= 0 && tv.tv_nsec < 1_000_000);
            let g_us = (tv.tv_sec as u64) * 1_000_000 + (tv.tv_nsec as u64);
            assert!(
                g_us >= h0_us.saturating_sub(10_000) && g_us <= h1_us.saturating_add(10_000),
                "gettimeofday {g_us} us vs host [{h0_us}, {h1_us}] us"
            );
            let tz = unsafe { ((data.base + 32) as *const [i32; 2]).read_volatile() };
            assert_eq!(tz, [0, 0]);

            // (tv, NULL) fills tv with zero traps and does not fault on NULL tz.
            let h0_us2 = host.realtime_nanos() / 1_000;
            let (exit_tv_only, regs_tv_only) = call_vdso(gtod_addr, data_addr, 0);
            let h1_us2 = host.realtime_nanos() / 1_000;
            assert_eq!(exit_tv_only, Exit::Syscall);
            assert_eq!(regs_tv_only.orig_rax, SYS_GETPID);
            assert_eq!(regs_tv_only.r15, 0);
            let tv2 = read_timespec(&data, 0);
            let g_us2 = (tv2.tv_sec as u64) * 1_000_000 + (tv2.tv_nsec as u64);
            assert!(
                g_us2 >= h0_us2.saturating_sub(10_000) && g_us2 <= h1_us2.saturating_add(10_000)
            );

            // (NULL, tz) zeroes tz and returns 0.
            unsafe {
                ((data.base + 32) as *mut [i32; 2]).write_volatile([-7, 13]);
            }
            let (exit2, regs2) = call_vdso(gtod_addr, 0, tz_addr);
            assert_eq!(exit2, Exit::Syscall);
            assert_eq!(regs2.orig_rax, SYS_GETPID);
            assert_eq!(regs2.r15, 0);
            let tz2 = unsafe { ((data.base + 32) as *const [i32; 2]).read_volatile() };
            assert_eq!(tz2, [0, 0]);

            // (NULL, NULL) returns 0 with zero traps and no fault.
            let (exit3, regs3) = call_vdso(gtod_addr, 0, 0);
            assert_eq!(exit3, Exit::Syscall);
            assert_eq!(regs3.orig_rax, SYS_GETPID);
            assert_eq!(regs3.r15, 0);
        }

        // 5. __vdso_time: both non-NULL `tloc` and NULL `tloc` (zero-trap).
        {
            let h0_s = host.realtime_nanos() / 1_000_000_000;
            let (exit, regs) = call_vdso(time_addr, data_addr, 0);
            let h1_s = host.realtime_nanos() / 1_000_000_000;
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_GETPID);
            let ret_sec = regs.r15;
            let stored_sec = read_i64(&data, 0) as u64;
            assert_eq!(ret_sec, stored_sec);
            assert!(
                ret_sec >= h0_s.saturating_sub(1) && ret_sec <= h1_s.saturating_add(1),
                "__vdso_time(tloc)={ret_sec} vs host [{h0_s}, {h1_s}]"
            );

            let h0_s2 = host.realtime_nanos() / 1_000_000_000;
            let (exit2, regs2) = call_vdso(time_addr, 0, 0);
            let h1_s2 = host.realtime_nanos() / 1_000_000_000;
            assert_eq!(exit2, Exit::Syscall);
            assert_eq!(regs2.orig_rax, SYS_GETPID);
            let ret_sec2 = regs2.r15;
            assert!(
                ret_sec2 >= h0_s2.saturating_sub(1) && ret_sec2 <= h1_s2.saturating_add(1),
                "__vdso_time(NULL)={ret_sec2} vs host [{h0_s2}, {h1_s2}]"
            );
        }

        // 6. Upper-32-bit garbage in `rdi` (SysV AMD64 C `int` argument only defines `edi`):
        //    both `__vdso_clock_gettime` and `__vdso_clock_getres` must handle it zero-trap!
        for &(dirty_rdi, expected_res_ns) in &[
            (0xDEAD_BEEF_0000_0001u64, 1i64), // CLOCK_MONOTONIC with upper garbage
            (0xFFFF_FFFF_0000_0000u64, 1i64), // CLOCK_REALTIME with upper garbage
        ] {
            let (exit_gt, regs_gt) = call_vdso(gettime_addr, dirty_rdi, data_addr);
            assert_eq!(exit_gt, Exit::Syscall);
            assert_eq!(
                regs_gt.orig_rax, SYS_GETPID,
                "dirty upper-32 rdi={dirty_rdi:#x} must take vDSO fast path"
            );
            assert_eq!(regs_gt.r15, 0);
            assert!(read_timespec(&data, 0).is_valid());

            let (exit_gr, regs_gr) = call_vdso(getres_addr, dirty_rdi, data_addr);
            assert_eq!(exit_gr, Exit::Syscall);
            assert_eq!(regs_gr.orig_rax, SYS_GETPID);
            assert_eq!(regs_gr.r15, 0);
            let res = read_timespec(&data, 0);
            assert_eq!((res.tv_sec, res.tv_nsec), (0, expected_res_ns));
        }

        // 7. Unsupported / invalid clock IDs MUST fall back to SYS_CLOCK_GETTIME (228)
        //    and SYS_CLOCK_GETRES (229) with `rdi` and `rsi` intact.
        for &unsupported_clk in &[
            CLOCK_PROCESS_CPUTIME_ID as u32 as u64,
            CLOCK_MONOTONIC_RAW as u32 as u64,
            CLOCK_BOOTTIME as u32 as u64,
            (-1i32) as u32 as u64,
        ] {
            let (exit_gt, regs_gt) = call_vdso(gettime_addr, unsupported_clk, data_addr);
            assert_eq!(exit_gt, Exit::Syscall);
            assert_eq!(regs_gt.orig_rax, SYS_CLOCK_GETTIME);
            assert_eq!(regs_gt.rdi, unsupported_clk);
            assert_eq!(regs_gt.rsi, data_addr);

            let (exit_gr, regs_gr) = call_vdso(getres_addr, unsupported_clk, data_addr);
            assert_eq!(exit_gr, Exit::Syscall);
            assert_eq!(regs_gr.orig_rax, SYS_CLOCK_GETRES);
            assert_eq!(regs_gr.rdi, unsupported_clk);
            assert_eq!(regs_gr.rsi, data_addr);
        }

        // 8. NULL tp in `__vdso_clock_gettime` MUST fall back to SYS_CLOCK_GETTIME (228).
        {
            let (exit, regs) = call_vdso(gettime_addr, CLOCK_MONOTONIC as u64, 0);
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_CLOCK_GETTIME);
            assert_eq!(regs.rdi, CLOCK_MONOTONIC as u64);
            assert_eq!(regs.rsi, 0);
        }

        // 9. Live 128-bit `mul` + `shrd` hardware verification:
        //    Force a huge tick delta (`delta = 2^36` ticks) whose product `delta * mult`
        //    exceeds `u64::MAX`, verifying live x86-64 hardware matches `VvarData::monotonic_at`.
        {
            let freq = calibrate_tsc_freq_hz(&host).unwrap();
            let now_tsc = read_tsc();
            let huge_delta_base = now_tsc.saturating_sub(1u64 << 36);
            let snap = vdso
                .updater_mut()
                .calibrate(
                    1_000_000_000,
                    1_700_000_000_000_000_000,
                    huge_delta_base,
                    freq,
                )
                .expect("calibrate huge delta");
            let c_before = read_tsc();
            let (exit, regs) = call_vdso(gettime_addr, CLOCK_MONOTONIC as u64, data_addr);
            let c_after = read_tsc();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_GETPID);
            assert_eq!(regs.r15, 0);
            let ts = read_timespec(&data, 0);
            assert!(ts.is_valid());
            let guest_ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
            let expected_lo = snap.monotonic_at(c_before);
            let expected_hi = snap.monotonic_at(c_after);
            assert!(
                (expected_lo..=expected_hi).contains(&guest_ns),
                "128-bit mul+shrd mismatch: guest={guest_ns} not in [{expected_lo}, {expected_hi}]"
            );
        }

        // 10. Live counter regression (`cntvct_base > rdtsc`) + backward CLOCK_REALTIME step
        //     while CLOCK_MONOTONIC stays clamped: `sub; mov edx, 0; cmovb` must clamp delta to 0
        //     (preventing unsigned wraparound!) for clock_gettime, gettimeofday, and time.
        {
            let freq = calibrate_tsc_freq_hz(&host).unwrap();
            let prev_clamp = vdso.updater().mono_clamp_ns();
            let future_tsc = read_tsc().saturating_add(1_000_000_000_000);
            let earlier_real_ns = 1_600_000_000_123_456_000u64;
            let snap = vdso
                .updater_mut()
                .calibrate(
                    prev_clamp.saturating_sub(50_000_000),
                    earlier_real_ns,
                    future_tsc,
                    freq,
                )
                .expect("calibrate future cntvct_base");
            assert!(snap.mono_base_ns >= prev_clamp);
            assert_eq!(snap.real_base_ns, earlier_real_ns);

            let (exit_m, regs_m) = call_vdso(gettime_addr, CLOCK_MONOTONIC as u64, data_addr);
            assert_eq!(exit_m, Exit::Syscall);
            assert_eq!(regs_m.orig_rax, SYS_GETPID);
            assert_eq!(regs_m.r15, 0);
            let ts_m = read_timespec(&data, 0);
            let mono_ns = (ts_m.tv_sec as u64) * 1_000_000_000 + (ts_m.tv_nsec as u64);
            assert_eq!(
                mono_ns, snap.mono_base_ns,
                "negative counter delta must clamp to 0 (no unsigned wrap)"
            );

            let (exit_g, regs_g) = call_vdso(gtod_addr, data_addr, 0);
            assert_eq!(exit_g, Exit::Syscall);
            assert_eq!(regs_g.orig_rax, SYS_GETPID);
            assert_eq!(regs_g.r15, 0);
            let tv = read_timespec(&data, 0);
            assert_eq!(tv.tv_sec, (earlier_real_ns / 1_000_000_000) as i64);
            assert_eq!(
                tv.tv_nsec,
                ((earlier_real_ns % 1_000_000_000) / 1_000) as i64
            );

            let (exit_t, regs_t) = call_vdso(time_addr, data_addr, 0);
            assert_eq!(exit_t, Exit::Syscall);
            assert_eq!(regs_t.orig_rax, SYS_GETPID);
            assert_eq!(regs_t.r15, earlier_real_ns / 1_000_000_000);
            assert_eq!(read_i64(&data, 0) as u64, earlier_real_ns / 1_000_000_000);

            // Restore live calibration for subsequent checks.
            vdso.updater_mut()
                .calibrate_from_host(&host)
                .expect("re-calibrate from host");
        }

        // 11. Seqlock-safe fallback mode (`set_fallback_required`) preserves clamp & clone_gen
        //     and causes clock_gettime, gettimeofday, and time to trap cleanly to raw syscalls.
        {
            let expected_clamp = vdso.updater().mono_clamp_ns();
            let expected_gen = vdso.updater_mut().bump_clone_generation();
            let fb_snap = vdso.updater_mut().set_fallback_required();
            assert_eq!(fb_snap.mult, 0);
            assert_eq!(fb_snap.shift, 0);
            assert_eq!(fb_snap.mono_clamp_ns, expected_clamp);
            assert_eq!(fb_snap.clone_generation, expected_gen);

            let (exit_gt, regs_gt) = call_vdso(gettime_addr, CLOCK_MONOTONIC as u64, data_addr);
            assert_eq!(exit_gt, Exit::Syscall);
            assert_eq!(regs_gt.orig_rax, SYS_CLOCK_GETTIME);
            assert_eq!(regs_gt.rdi, CLOCK_MONOTONIC as u64);
            assert_eq!(regs_gt.rsi, data_addr);

            let (exit_gtod, regs_gtod) = call_vdso(gtod_addr, data_addr, data_addr + 32);
            assert_eq!(exit_gtod, Exit::Syscall);
            assert_eq!(regs_gtod.orig_rax, SYS_GETTIMEOFDAY);
            assert_eq!(regs_gtod.rdi, data_addr);
            assert_eq!(regs_gtod.rsi, data_addr + 32);

            let (exit_t, regs_t) = call_vdso(time_addr, data_addr, 0);
            assert_eq!(exit_t, Exit::Syscall);
            assert_eq!(regs_t.orig_rax, SYS_TIME);
            assert_eq!(regs_t.rdi, data_addr);

            // Re-enable fast path via `calibrate_from_host`.
            vdso.updater_mut()
                .calibrate_from_host(&host)
                .expect("re-enable fast path");
        }

        // 12. Exercise `freeze_for_snapshot_from_host` on live Linux x86-64.
        {
            let before_clamp = vdso.updater().mono_clamp_ns();
            let frozen = vdso.updater_mut().freeze_for_snapshot_from_host();
            assert!(frozen.mono_clamp_ns >= before_clamp);
            assert!(frozen.is_calibrated());
        }

        // Release closure borrow on `vcpu` before direct `platform.run` calls below.
        let _ = call_vdso;

        // 13. Callee-saved GPRs (`rbx`, `rbp`, `r12`..`r15`), stack-free + red-zone safety
        //     (RO return slot directly above an unmapped guard page on fast paths; completely
        //     unmapped `rsp` on fallback path), and 512-byte FXSAVE FP/SSE state MUST be
        //     bit-for-bit preserved across ALL 4 vDSO routines and `syscall` fallback!
        for &(fn_addr, rdi, rsi, expected_syscall, use_unmapped_rsp) in &[
            (
                gettime_addr,
                CLOCK_MONOTONIC as u64,
                data_addr,
                SYS_GETPID,
                false,
            ),
            (gtod_addr, data_addr, data_addr + 32, SYS_GETPID, false),
            (time_addr, data_addr, 0, SYS_GETPID, false),
            (
                getres_addr,
                CLOCK_MONOTONIC as u64,
                data_addr,
                SYS_GETPID,
                false,
            ),
            (
                gettime_addr,
                CLOCK_PROCESS_CPUTIME_ID as u64,
                data_addr,
                SYS_CLOCK_GETTIME,
                true,
            ),
        ] {
            let init_rsp = if use_unmapped_rsp {
                0x0000_0000_0077_FFF0 // 100% unmapped SP (proves zero stack touch before fallback!)
            } else {
                ro_ret_page_addr // RO return slot directly above unmapped red-zone guard page!
            };
            let mut regs = X86_64::init_user_regs(fn_addr, init_rsp);
            regs.rdi = rdi;
            regs.rsi = rsi;
            regs.rbx = 0xBBBB_BBBB_BBBB_BBBB;
            regs.rbp = 0xB0B0_B0B0_B0B0_B0B0;
            regs.r12 = 0x1212_1212_1212_1212;
            regs.r13 = 0x1313_1313_1313_1313;
            regs.r14 = 0x1414_1414_1414_1414;
            regs.r15 = 0x1515_1515_1515_1515;

            let mut fp_in = FpState::default_user();
            for (i, slot) in fp_in.xmm_space.iter_mut().enumerate() {
                *slot = [
                    0x1000_0000_0000_0001u64.wrapping_mul((i + 1) as u64),
                    0x2000_0000_0000_0003u64.wrapping_mul((i + 1) as u64),
                ];
            }
            platform
                .set_fp_state(vcpu, &fx_image(&platform, &fp_in))
                .expect("set_fp_state");
            // Read back normalized host FXSAVE image (e.g. host mxcsr_mask) before run.
            let mut before_fp_bytes = vec![0u8; FP_BUF];
            platform
                .get_fp_state(vcpu, &mut before_fp_bytes)
                .expect("get_fp_state before");
            let before_fp =
                FpState::from_le_bytes(before_fp_bytes[..FpState::FXSAVE_SIZE].try_into().unwrap());
            assert_eq!(before_fp.xmm_space, fp_in.xmm_space);

            let exit = platform
                .run(vcpu, space, &mut regs)
                .expect("callee-saved run");
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, expected_syscall);
            if use_unmapped_rsp {
                assert_eq!(regs.rsp, init_rsp, "unmapped rsp clobbered on fallback");
            } else {
                // `ret` pops the 8-byte return address from `[ro_ret_page_addr]` and lands on sentinel.
                assert_eq!(regs.rsp, ro_ret_page_addr + 8, "rsp mismatch after ret");
            }
            assert_eq!(regs.rbx, 0xBBBB_BBBB_BBBB_BBBB, "rbx clobbered");
            assert_eq!(regs.rbp, 0xB0B0_B0B0_B0B0_B0B0, "rbp clobbered");
            assert_eq!(regs.r12, 0x1212_1212_1212_1212, "r12 clobbered");
            assert_eq!(regs.r13, 0x1313_1313_1313_1313, "r13 clobbered");
            assert_eq!(regs.r14, 0x1414_1414_1414_1414, "r14 clobbered");
            assert_eq!(regs.r15, 0x1515_1515_1515_1515, "r15 clobbered");

            let mut after_fp_bytes = vec![0u8; FP_BUF];
            platform
                .get_fp_state(vcpu, &mut after_fp_bytes)
                .expect("get_fp_state after");
            let mut after_fp =
                FpState::from_le_bytes(after_fp_bytes[..FpState::FXSAVE_SIZE].try_into().unwrap());
            // `mxcsr_mask` is a read-only hardware capability field populated by `FXSAVE`
            // (e.g. `0x0002_ffff` on AMD CPUs vs `FpState::DEFAULT_MXCSR_MASK` `0xffff`).
            assert_ne!(after_fp.mxcsr_mask, 0);
            after_fp.mxcsr_mask = before_fp.mxcsr_mask;
            assert_eq!(after_fp, before_fp, "FP/SSE state clobbered");
        }

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        vdso.release(&host).expect("release vdso");
        host.release_region(ro_ret_page.id).unwrap();
        host.release_region(stack.id).unwrap();
        host.release_region(data.id).unwrap();
        host.release_region(sentinel.id).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    fn k5_x86_64_live_concurrent_recalibration_and_clone_gen_stress() {
        let host = LinuxHost::new();
        assert!(has_invariant_tsc());
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(603),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we release `vdso` after dropping `space`.
        let mut vdso =
            unsafe { install_x86_64_vdso(&host, &platform, space) }.expect("install_x86_64_vdso");
        let img = build_x86_64_vdso_image();
        let gettime_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_VDSO_CLOCK_GETTIME).unwrap();

        let code_addr = 0x0000_0000_005C_0000u64;
        let data_addr = 0x0000_0000_005D_0000u64;
        let stack_addr = 0x0000_0000_005E_0000u64;
        let code = map_code(&host, &platform, space, code_addr, HARNESS_MONO_LOOP);
        let data = map_page(
            &host,
            &platform,
            space,
            data_addr,
            Prot::READ.union(Prot::WRITE),
        );
        let stack = map_page(
            &host,
            &platform,
            space,
            stack_addr,
            Prot::READ.union(Prot::WRITE),
        );

        let mut regs = X86_64::init_user_regs(code_addr, stack_addr + 4096);
        regs.r12 = gettime_addr;
        regs.r13 = data_addr;
        regs.rbx = 200_000;
        regs.r14 = 0;
        regs.r15 = 0;
        regs.rbp = 1_000_000_000;

        struct SetDoneOnDrop<'a>(&'a AtomicBool);
        impl Drop for SetDoneOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let done = AtomicBool::new(false);
        let ready = AtomicBool::new(false);
        let calibrations = AtomicU64::new(0);
        let bumps = AtomicU64::new(0);

        let exit = thread::scope(|s| {
            let updater = vdso.updater_mut();
            let host_ref = &host;
            let done_ref = &done;
            let ready_ref = &ready;
            let cal_ref = &calibrations;
            let bump_ref = &bumps;

            let writer = s.spawn(move || {
                loop {
                    updater
                        .calibrate_from_host(host_ref)
                        .expect("concurrent calibrate");
                    let n = cal_ref.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 {
                        ready_ref.store(true, Ordering::Release);
                    }
                    if n.is_multiple_of(4) {
                        updater.bump_clone_generation();
                        bump_ref.fetch_add(1, Ordering::Relaxed);
                    }
                    if done_ref.load(Ordering::Acquire) {
                        break;
                    }
                    thread::yield_now();
                }
            });

            while !ready.load(Ordering::Acquire) {
                thread::yield_now();
            }

            let res = {
                let _done_guard = SetDoneOnDrop(&done);
                platform.run(vcpu, space, &mut regs).expect("run")
            };
            writer.join().expect("writer thread joined");
            res
        });

        assert_eq!(exit, Exit::Syscall);
        assert_eq!(regs.orig_rax, SYS_GETPID);
        assert_eq!(regs.rbx, 0, "all 200,000 guest calls completed");
        assert_eq!(
            regs.r15, 0,
            "ZERO torn reads or backward jumps permitted under concurrent recalibration"
        );
        assert!(
            calibrations.load(Ordering::Relaxed) > 0,
            "concurrent writer must have performed recalibrations"
        );
        assert_eq!(
            vdso.updater().snapshot().clone_generation,
            bumps.load(Ordering::Relaxed)
        );

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        vdso.release(&host).expect("release vdso");
        host.release_region(stack.id).unwrap();
        host.release_region(data.id).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    #[ignore = "benchmark: head-to-head x86-64 vDSO vs ptrace syscall vs native Linux clock_gettime"]
    fn bench_k5_x86_64_vdso_vs_ptrace_vs_native() {
        unsafe extern "C" {
            fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
        }

        let host = LinuxHost::new();
        assert!(has_invariant_tsc());
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(699),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we tear down via `vdso.release` after dropping `space`.
        let vdso =
            unsafe { install_x86_64_vdso(&host, &platform, space) }.expect("install_x86_64_vdso");
        let img = build_x86_64_vdso_image();
        let gettime_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_VDSO_CLOCK_GETTIME).unwrap();

        let vdso_code_addr = 0x0000_0000_0060_0000u64;
        let trap_code_addr = 0x0000_0000_0061_0000u64;
        let data_addr = 0x0000_0000_0062_0000u64;
        let stack_addr = 0x0000_0000_0063_0000u64;
        let vdso_code = map_code(
            &host,
            &platform,
            space,
            vdso_code_addr,
            HARNESS_BENCH_VDSO_LOOP,
        );
        let trap_code = map_code(
            &host,
            &platform,
            space,
            trap_code_addr,
            HARNESS_BENCH_TRAP_LOOP,
        );
        let data = map_page(
            &host,
            &platform,
            space,
            data_addr,
            Prot::READ.union(Prot::WRITE),
        );
        let stack = map_page(
            &host,
            &platform,
            space,
            stack_addr,
            Prot::READ.union(Prot::WRITE),
        );

        // Warm up runner thread & vDSO caches.
        {
            let mut regs = X86_64::init_user_regs(vdso_code_addr, stack_addr + 4096);
            regs.r12 = gettime_addr;
            regs.r13 = data_addr;
            regs.rbx = 1_000;
            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        }

        // 1. Guest `__vdso_clock_gettime(CLOCK_MONOTONIC)` via x86-64 vDSO (100,000 calls x 5 runs).
        const VDSO_CALLS: u64 = 100_000;
        const ROUNDS: usize = 5;
        let mut vdso_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let mut regs = X86_64::init_user_regs(vdso_code_addr, stack_addr + 4096);
            regs.r12 = gettime_addr;
            regs.r13 = data_addr;
            regs.rbx = VDSO_CALLS;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut regs).expect("vdso run");
            let dt = t0.elapsed();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.orig_rax, SYS_GETPID);
            assert_eq!(regs.rbx, 0);
            vdso_ns_per_call.push(dt.as_nanos() as f64 / VDSO_CALLS as f64);
        }

        // 2. Guest trapping `syscall` `SYS_CLOCK_GETTIME` inside PtracePlatform (2,000 calls).
        const TRAP_CALLS: usize = 2_000;
        let mut trap_samples_ns = Vec::with_capacity(TRAP_CALLS);
        let mut trap_regs = X86_64::init_user_regs(trap_code_addr, stack_addr + 4096);
        trap_regs.rsi = data_addr;
        for _ in 0..TRAP_CALLS {
            trap_regs.rdi = CLOCK_MONOTONIC as u64;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut trap_regs).expect("trap run");
            debug_assert_eq!(exit, Exit::Syscall);
            debug_assert_eq!(trap_regs.orig_rax, SYS_CLOCK_GETTIME);
            debug_assert_eq!(trap_regs.rdi, CLOCK_MONOTONIC as u64);
            let now_ns = host.monotonic_nanos();
            let ts = Timespec::from_nanos(now_ns);
            // SAFETY: `data.base` is mapped RW in the warden.
            unsafe {
                (data.base as *mut Timespec).write_volatile(ts);
            }
            trap_regs.rax = 0;
            trap_samples_ns.push(t0.elapsed().as_nanos() as u64);
        }

        // 3. Native Linux `clock_gettime(CLOCK_MONOTONIC)` via libc/kernel vDSO (100,000 calls x 5 runs).
        const NATIVE_CALLS: usize = 100_000;
        let mut native_vdso_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let mut ts = Timespec::default();
            let t0 = Instant::now();
            for _ in 0..NATIVE_CALLS {
                // SAFETY: `&mut ts` is a valid aligned `Timespec`.
                let rc = unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
                std::hint::black_box(rc);
                std::hint::black_box(&ts);
            }
            let dt = t0.elapsed();
            native_vdso_ns_per_call.push(dt.as_nanos() as f64 / NATIVE_CALLS as f64);
        }

        // 4. Native Linux raw `SYS_clock_gettime` syscall via `LinuxHost::monotonic_nanos`.
        let mut native_syscall_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let t0 = Instant::now();
            for _ in 0..NATIVE_CALLS {
                let ns = host.monotonic_nanos();
                std::hint::black_box(ns);
            }
            let dt = t0.elapsed();
            native_syscall_ns_per_call.push(dt.as_nanos() as f64 / NATIVE_CALLS as f64);
        }

        let summary_f64 = |mut v: Vec<f64>| -> (f64, f64, f64) {
            v.sort_by(|a, b| a.total_cmp(b));
            let avg = v.iter().sum::<f64>() / v.len() as f64;
            (avg, v[0], v[v.len() - 1])
        };

        let (vdso_avg, vdso_min, vdso_max) = summary_f64(vdso_ns_per_call);
        let (nat_v_avg, nat_v_min, nat_v_max) = summary_f64(native_vdso_ns_per_call);
        let (nat_s_avg, nat_s_min, nat_s_max) = summary_f64(native_syscall_ns_per_call);

        trap_samples_ns.sort_unstable();
        let trap_avg_ns = trap_samples_ns.iter().sum::<u64>() as f64 / trap_samples_ns.len() as f64;
        let trap_p50_ns = trap_samples_ns[trap_samples_ns.len() / 2] as f64;
        let trap_p95_ns = trap_samples_ns[(trap_samples_ns.len() * 95) / 100] as f64;

        let speedup_vs_ptrace = trap_avg_ns / vdso_avg;
        let tsc_hz = calibrate_tsc_freq_hz(&host).unwrap();

        println!("=== K5 x86-64 Linux vDSO Head-to-Head Benchmark (TSC={tsc_hz} Hz) ===");
        println!(
            "Guest rvisor x86-64 vDSO (100,000 calls x {ROUNDS}, 0 traps): avg={vdso_avg:.2} ns/call (min={vdso_min:.2}, max={vdso_max:.2})"
        );
        println!(
            "Guest ptrace syscall trap (2,000 calls):                      avg={:.2} us/call ({trap_avg_ns:.0} ns, p50={:.2} us, p95={:.2} us)",
            trap_avg_ns / 1_000.0,
            trap_p50_ns / 1_000.0,
            trap_p95_ns / 1_000.0
        );
        println!(
            "Native Linux clock_gettime (libc/vDSO, 100,000 x {ROUNDS}):   avg={nat_v_avg:.2} ns/call (min={nat_v_min:.2}, max={nat_v_max:.2})"
        );
        println!(
            "Native Linux clock_gettime (raw syscall, 100,000 x {ROUNDS}): avg={nat_s_avg:.2} ns/call (min={nat_s_min:.2}, max={nat_s_max:.2})"
        );
        println!("Speedup (rvisor x86-64 vDSO vs ptrace syscall): {speedup_vs_ptrace:.1}x");

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        vdso.release(&host).expect("release vdso");
        host.release_region(stack.id).unwrap();
        host.release_region(data.id).unwrap();
        host.release_region(trap_code.id).unwrap();
        host.release_region(vdso_code.id).unwrap();
    }
}
