use super::*;
use crate::arm64::{ARM64_LAYOUT, Arm64};
use crate::x86_64::{X86_64, X86_64_LAYOUT};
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

fn make_minimal_elf_image(ehdr: &Elf64Ehdr, phdrs: &[Elf64Phdr], payload_len: usize) -> Vec<u8> {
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
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32,
        0x10,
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
    let parsed_null =
        parse_elf64::<Arm64>(&img_with_null).expect("PT_NULL must be ignored during validation");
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

#[test]
fn validate_mapped_range_for_handles_zero_memsz_and_u64_overflow() {
    let base_seg = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: 0x40_0000,
        p_paddr: 0x40_0000,
        p_filesz: 0,
        p_memsz: 0,
        p_align: 4096,
    };

    // Zero-sized segment at a page-aligned user-mappable address yields an empty range.
    assert_eq!(
        base_seg.validate_mapped_range_for::<X86_64>(0, 0),
        Ok(0x40_0000..0x40_0000)
    );

    // Zero-sized segment at an unaligned user-mappable address still spans its containing page.
    let unaligned_zero = Elf64Phdr {
        p_vaddr: 0x40_0123,
        ..base_seg
    };
    assert_eq!(
        unaligned_zero.validate_mapped_range_for::<X86_64>(1, 0),
        Ok(0x40_0000..0x40_1000)
    );

    // Zero-sized segment inside low_reserved or at guest_max_addr is rejected.
    let low_zero = Elf64Phdr {
        p_vaddr: 0,
        ..base_seg
    };
    assert_eq!(
        low_zero.validate_mapped_range_for::<X86_64>(2, 0),
        Err(ElfError::InvalidProgramHeader { index: 2 })
    );
    let high_zero = Elf64Phdr {
        p_vaddr: X86_64_LAYOUT.guest_max_addr,
        ..base_seg
    };
    assert_eq!(
        high_zero.validate_mapped_range_for::<X86_64>(3, 0),
        Err(ElfError::InvalidProgramHeader { index: 3 })
    );

    // Unaligned load_base is rejected.
    assert_eq!(
        base_seg.validate_mapped_range_for::<X86_64>(4, 0x100),
        Err(ElfError::InvalidProgramHeader { index: 4 })
    );

    // Overflow in p_vaddr + load_base.
    let overflow_base = Elf64Phdr {
        p_vaddr: u64::MAX - 0xfff,
        p_memsz: 0x100,
        ..base_seg
    };
    assert_eq!(
        overflow_base.validate_mapped_range_for::<X86_64>(5, 0x2000),
        Err(ElfError::InvalidProgramHeader { index: 5 })
    );

    // Overflow in start + p_memsz.
    let overflow_memsz = Elf64Phdr {
        p_vaddr: 0x40_0000,
        p_memsz: u64::MAX,
        ..base_seg
    };
    assert_eq!(
        overflow_memsz.validate_mapped_range_for::<X86_64>(6, 0),
        Err(ElfError::InvalidProgramHeader { index: 6 })
    );

    // Overflow when rounding `end` up to the next page multiple.
    let overflow_round = Elf64Phdr {
        p_vaddr: u64::MAX - 0x20,
        p_memsz: 0x20,
        ..base_seg
    };
    assert_eq!(
        overflow_round.validate_mapped_range_for::<X86_64>(7, 0),
        Err(ElfError::InvalidProgramHeader { index: 7 })
    );
}

#[test]
fn phdr_vaddr_returns_none_when_uncovered_or_overflowing() {
    let mut ehdr = make_valid_arm64_ehdr(ET_DYN, 1);

    // PT_PHDR present, but load_bias + p_vaddr overflows u64.
    let pt_phdr = Elf64Phdr {
        p_type: PT_PHDR,
        p_flags: PF_R,
        p_offset: 64,
        p_vaddr: 0x1000,
        p_paddr: 0x1000,
        p_filesz: 56,
        p_memsz: 56,
        p_align: 8,
    };
    let parsed_pt_phdr = ParsedElf64 {
        ehdr,
        phdrs: vec![pt_phdr],
    };
    assert_eq!(parsed_pt_phdr.phdr_vaddr(u64::MAX - 0x100), None);

    // No PT_PHDR and no PT_LOAD covering e_phoff..e_phoff+56 -> None.
    let non_covering_load = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_X,
        p_offset: 0x1000,
        p_vaddr: 0x1000,
        p_paddr: 0x1000,
        p_filesz: 0x1000,
        p_memsz: 0x1000,
        p_align: 4096,
    };
    let parsed_uncovered = ParsedElf64 {
        ehdr,
        phdrs: vec![non_covering_load],
    };
    assert_eq!(parsed_uncovered.phdr_vaddr(0), None);

    // Fallback PT_LOAD covers phdr table, but load_bias + seg.p_vaddr overflows u64.
    let covering_load = Elf64Phdr {
        p_offset: 0,
        p_vaddr: 0x40_0000,
        p_paddr: 0x40_0000,
        p_filesz: 0x1000,
        p_memsz: 0x1000,
        ..non_covering_load
    };
    let parsed_overflow_load = ParsedElf64 {
        ehdr,
        phdrs: vec![covering_load],
    };
    assert_eq!(parsed_overflow_load.phdr_vaddr(u64::MAX - 0x1000), None);

    // e_phoff + phdr_table_size overflows u64 -> None.
    ehdr.e_phoff = u64::MAX - 16;
    let parsed_overflow_phoff = ParsedElf64 {
        ehdr,
        phdrs: vec![covering_load],
    };
    assert_eq!(parsed_overflow_phoff.phdr_vaddr(0), None);
}

#[test]
fn initial_stack_image_rejects_out_of_bounds_and_unterminated_cstr() {
    let spec = InitialStackSpec {
        stack_top: X86_64_LAYOUT.default_stack_top,
        argv: &[b"/bin/app"],
        envp: &[],
        execfn: None,
        random: [0x11; 16],
        auxv: &[],
    };
    let mut img = build_initial_stack::<X86_64>(&spec).expect("x86_64 stack build must succeed");

    // Out-of-bounds addresses below sp and at/above stack_top return None.
    assert_eq!(img.offset_of(img.sp - 1), None);
    assert_eq!(img.offset_of(img.stack_top), None);
    assert_eq!(img.offset_of(img.stack_top + 16), None);

    assert_eq!(img.read_u64(img.sp - 8), None);
    assert_eq!(img.read_u64(img.stack_top), None);
    assert_eq!(img.read_u64(img.stack_top - 4), None);

    assert_eq!(img.slice(img.sp - 1, 1), None);
    assert_eq!(img.slice(img.stack_top, 1), None);
    assert_eq!(img.slice(img.stack_top - 4, 8), None);
    assert_eq!(img.slice(img.sp, usize::MAX), None);

    assert_eq!(img.read_cstr(img.sp - 1), None);
    assert_eq!(img.read_cstr(img.stack_top), None);

    // Unterminated C-string (no NUL byte through the end of the image) returns None.
    img.bytes.fill(b'A');
    assert_eq!(img.read_cstr(img.sp), None);
    assert_eq!(img.read_cstr(img.stack_top - 1), None);
}
