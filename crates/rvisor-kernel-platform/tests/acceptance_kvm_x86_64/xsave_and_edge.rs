use crate::harness::*;

#[test]
fn kvm_x86_64_cpuid_feature_masking_and_fxsave_xcr0_cap() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(PAGE).expect("alloc backing");

    // +0x00: CPUID leaf 1 -> r12 = ECX, r13 = EDX, syscall
    let leaf1_code: &[u8] = &[
        0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
        0x31, 0xc9, // xor ecx, ecx
        0x0f, 0xa2, // cpuid
        0x49, 0x89, 0xcc, // mov r12, rcx
        0x49, 0x89, 0xd5, // mov r13, rdx
        0x0f, 0x05, // syscall
    ];
    // +0x20: CPUID leaf 7 subleaf 0 -> r12 = EBX, r13 = ECX, r14 = EDX, syscall
    let leaf7_code: &[u8] = &[
        0xb8, 0x07, 0x00, 0x00, 0x00, // mov eax, 7
        0x31, 0xc9, // xor ecx, ecx
        0x0f, 0xa2, // cpuid
        0x49, 0x89, 0xdc, // mov r12, rbx
        0x49, 0x89, 0xcd, // mov r13, rcx
        0x49, 0x89, 0xd6, // mov r14, rdx
        0x0f, 0x05, // syscall
    ];
    // +0x40: CPUID leaf 0xD subleaf 0 -> r12 = EAX, r13 = EBX, r14 = ECX, r15 = EDX, syscall
    let leaf0d_code: &[u8] = &[
        0xb8, 0x0d, 0x00, 0x00, 0x00, // mov eax, 0x0d
        0x31, 0xc9, // xor ecx, ecx
        0x0f, 0xa2, // cpuid
        0x49, 0x89, 0xc4, // mov r12, rax
        0x49, 0x89, 0xdd, // mov r13, rbx
        0x49, 0x89, 0xce, // mov r14, rcx
        0x49, 0x89, 0xd7, // mov r15, rdx
        0x0f, 0x05, // syscall
    ];
    write_bytes(backing.base, 0x00, leaf1_code);
    write_bytes(backing.base, 0x20, leaf7_code);
    write_bytes(backing.base, 0x40, leaf0d_code);

    let space = kvm.new_address_space().expect("new_address_space");
    let code_va = 0x0040_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    const BIT_FMA: u32 = 1 << 12;
    const BIT_SSE4_2: u32 = 1 << 20;
    const BIT_XSAVE: u32 = 1 << 26;
    const BIT_AVX: u32 = 1 << 28;
    const BIT_F16C: u32 = 1 << 29;
    const BIT_FSGSBASE: u32 = 1 << 0;
    const BIT_AVX2: u32 = 1 << 5;
    const BIT_MPX: u32 = 1 << 14;
    const BIT_AVX512F: u32 = 1 << 16;
    const BIT_PKU: u32 = 1 << 3;
    const BIT_OSPKE: u32 = 1 << 4;
    const BIT_AMX_TILE: u32 = 1 << 24;
    const XFEATURE_MASK_AVX512: u64 =
        XFEATURE_MASK_OPMASK | XFEATURE_MASK_ZMM_HI256 | XFEATURE_MASK_HI16_ZMM;

    // `host_cpu_features()` must strip FSGSBASE/MPX/PKU/AMX and align `xcr0` with `caps().fp_state`.
    let fp_layout = kvm.caps().fp_state;
    let host_features = kvm.host_cpu_features();
    assert_eq!(host_features.leaf7_ebx & (BIT_FSGSBASE | BIT_MPX), 0);
    assert_eq!(host_features.leaf7_ecx & (BIT_PKU | BIT_OSPKE), 0);
    assert_eq!(host_features.leaf7_edx & BIT_AMX_TILE, 0);
    if (host_features.leaf1_ecx & BIT_XSAVE) != 0 {
        assert_eq!(host_features.xcr0, fp_layout.feature_mask);
    }
    assert_ne!(
        host_features.leaf1_ecx & BIT_SSE4_2,
        0,
        "expected host CPUID leaf 1 ECX to advertise SSE4.2 (got 0x{:08x})",
        host_features.leaf1_ecx
    );

    // vCPU 0: default (unmasked) CPUID — passes through host+KVM vector features while
    // keeping FSGSBASE/MPX/PKU/AMX stripped and leaf 0xD coherent with `caps().fp_state`.
    let vcpu_full = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu full");
    let mut regs_full = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(vcpu_full, space, &mut regs_full)
            .expect("run leaf1 full"),
        Exit::Syscall
    );
    let full_ecx = regs_full.r12 as u32;
    assert_ne!(full_ecx & BIT_SSE4_2, 0, "unmasked guest should see SSE4.2");
    assert_eq!(
        (full_ecx & BIT_AVX) != 0,
        (fp_layout.feature_mask & XFEATURE_MASK_YMM) != 0,
        "AVX CPUID bit must match YMM bit in fp_state.feature_mask"
    );

    regs_full.rip = code_va + 0x20;
    assert_eq!(
        kvm.run(vcpu_full, space, &mut regs_full)
            .expect("run leaf7 full"),
        Exit::Syscall
    );
    let full_leaf7_ebx = regs_full.r12 as u32;
    let full_leaf7_ecx = regs_full.r13 as u32;
    let full_leaf7_edx = regs_full.r14 as u32;
    assert_eq!(
        full_leaf7_ebx & (BIT_FSGSBASE | BIT_MPX),
        0,
        "FSGSBASE and MPX must always be stripped"
    );
    assert_eq!(
        full_leaf7_ecx & (BIT_PKU | BIT_OSPKE),
        0,
        "PKU and OSPKE must always be stripped"
    );
    assert_eq!(
        full_leaf7_edx & BIT_AMX_TILE,
        0,
        "AMX_TILE must always be stripped"
    );
    assert_eq!(
        (full_leaf7_ebx & BIT_AVX512F) != 0,
        (fp_layout.feature_mask & XFEATURE_MASK_AVX512) == XFEATURE_MASK_AVX512,
        "AVX512F CPUID bit must match AVX-512 bits in fp_state.feature_mask"
    );

    if (full_ecx & BIT_XSAVE) != 0 {
        regs_full.rip = code_va + 0x40;
        assert_eq!(
            kvm.run(vcpu_full, space, &mut regs_full)
                .expect("run leaf0d full"),
            Exit::Syscall
        );
        let xcr0_lo = regs_full.r12 as u32;
        let xsave_cur_sz = regs_full.r13 as u32;
        let xsave_max_sz = regs_full.r14 as u32;
        let xcr0_hi = regs_full.r15 as u32;
        assert_eq!(xcr0_lo, fp_layout.feature_mask as u32);
        assert_eq!(xcr0_hi, (fp_layout.feature_mask >> 32) as u32);
        assert_eq!(xsave_cur_sz, fp_layout.size);
        assert_eq!(xsave_max_sz, fp_layout.size);
    }

    // vCPU 1: caller mask clearing SSE4.2 and AVX (while attempting to request FSGSBASE/PKU/AMX).
    // Dependent sweep must clear FMA/F16C/AVX2/AVX512F and cap leaf 0xD back to FPSSE (576B).
    let mut reduced = host_features;
    reduced.leaf1_ecx &= !(BIT_SSE4_2 | BIT_AVX);
    reduced.leaf7_ebx |= BIT_FSGSBASE | BIT_MPX;
    reduced.leaf7_ecx |= BIT_PKU | BIT_OSPKE;
    reduced.leaf7_edx |= BIT_AMX_TILE;

    let vcpu_masked = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: reduced,
        })
        .expect("new_vcpu masked");
    let mut regs_masked = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(vcpu_masked, space, &mut regs_masked)
            .expect("run leaf1 masked"),
        Exit::Syscall
    );
    let masked_ecx = regs_masked.r12 as u32;
    let masked_edx = regs_masked.r13 as u32;
    assert_eq!(
        masked_ecx & (BIT_SSE4_2 | BIT_AVX | BIT_FMA | BIT_F16C),
        0,
        "masked guest must NOT observe SSE4.2 or AVX/FMA/F16C (got 0x{masked_ecx:08x})"
    );
    assert_ne!(masked_ecx, full_ecx);
    assert_ne!(masked_edx & (1 << 26), 0, "SSE2 bit must stay enabled");

    regs_masked.rip = code_va + 0x20;
    assert_eq!(
        kvm.run(vcpu_masked, space, &mut regs_masked)
            .expect("run leaf7 masked"),
        Exit::Syscall
    );
    assert_eq!(
        (regs_masked.r12 as u32) & (BIT_FSGSBASE | BIT_MPX | BIT_AVX2 | BIT_AVX512F),
        0,
        "caller mask clearing AVX must sweep AVX2/AVX512F and never re-enable FSGSBASE/MPX"
    );
    assert_eq!(
        (regs_masked.r13 as u32) & (BIT_PKU | BIT_OSPKE),
        0,
        "caller mask must not re-enable PKU/OSPKE"
    );
    assert_eq!(
        (regs_masked.r14 as u32) & BIT_AMX_TILE,
        0,
        "caller mask must not re-enable AMX_TILE"
    );

    if (masked_ecx & BIT_XSAVE) != 0 {
        regs_masked.rip = code_va + 0x40;
        assert_eq!(
            kvm.run(vcpu_masked, space, &mut regs_masked)
                .expect("run leaf0d masked"),
            Exit::Syscall
        );
        let expected_fpsse_sz = (FpState::FXSAVE_SIZE + XSTATE_HEADER_SIZE) as u32;
        assert_eq!(regs_masked.r12 as u32, XFEATURE_MASK_FPSSE as u32);
        assert_eq!(regs_masked.r15 as u32, 0);
        assert_eq!(regs_masked.r13 as u32, expected_fpsse_sz);
        assert_eq!(regs_masked.r14 as u32, expected_fpsse_sz);

        // Passing a full-platform-mask XSAVE image to a narrowed-XCR0 vCPU must
        // filter to that vCPU's `xcr0` (`FPSSE`) and zero higher components.
        let mut wide_img = fp_state_to_image(&kvm, &FpState::default_user());
        if wide_img.len() > XSTATE_MIN_SIZE {
            wide_img[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
                .copy_from_slice(&fp_layout.feature_mask.to_le_bytes());
            wide_img[XSTATE_MIN_SIZE..].fill(0xaa);
        }
        kvm.set_fp_state(vcpu_masked, &wide_img)
            .expect("set_fp_state on narrowed-XCR0 vCPU must filter cleanly");
        let mut narrow_out = vec![0u8; fp_layout.size as usize];
        kvm.get_fp_state(vcpu_masked, &mut narrow_out)
            .expect("get_fp_state on narrowed-XCR0 vCPU");
        let narrow_bv = u64::from_le_bytes(
            narrow_out[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
                .try_into()
                .unwrap(),
        );
        assert_eq!(narrow_bv, XFEATURE_MASK_FPSSE);
        assert!(
            narrow_out[XSTATE_MIN_SIZE..].iter().all(|&b| b == 0),
            "extended components above narrowed vCPU xcr0 must read back zero"
        );
    }

    // vCPU 2 (when host+KVM expose AVX-512): caller mask clearing AVX512F while keeping AVX/AVX2.
    if (fp_layout.feature_mask & XFEATURE_MASK_AVX512) == XFEATURE_MASK_AVX512 {
        let mut avx2_only = host_features;
        avx2_only.leaf7_ebx &= !BIT_AVX512F;
        let vcpu_avx2 = kvm
            .new_vcpu(&VcpuConfig {
                id: VcpuId(2),
                cpu_features: avx2_only,
            })
            .expect("new_vcpu avx2_only");
        let mut regs_avx2 = X86_64::init_user_regs(code_va, code_va);
        assert_eq!(
            kvm.run(vcpu_avx2, space, &mut regs_avx2)
                .expect("run leaf1 avx2"),
            Exit::Syscall
        );
        assert_ne!(
            (regs_avx2.r12 as u32) & BIT_AVX,
            0,
            "AVX must stay enabled when only AVX512F is masked off"
        );
        regs_avx2.rip = code_va + 0x20;
        assert_eq!(
            kvm.run(vcpu_avx2, space, &mut regs_avx2)
                .expect("run leaf7 avx2"),
            Exit::Syscall
        );
        assert_eq!(
            (regs_avx2.r12 as u32) & BIT_AVX512F,
            0,
            "AVX512F must be cleared"
        );
        regs_avx2.rip = code_va + 0x40;
        assert_eq!(
            kvm.run(vcpu_avx2, space, &mut regs_avx2)
                .expect("run leaf0d avx2"),
            Exit::Syscall
        );
        assert_eq!(
            regs_avx2.r12 as u32,
            (XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM) as u32
        );
        assert_eq!(regs_avx2.r13 as u32, 832);
        assert_eq!(regs_avx2.r14 as u32, 832);
        kvm.destroy_vcpu(vcpu_avx2).expect("destroy avx2_only");
    }

    kvm.destroy_vcpu(vcpu_masked).expect("destroy masked");
    kvm.destroy_vcpu(vcpu_full).expect("destroy full");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_cve_2012_0217_noncanonical_and_high_canonical_rip_after_syscall() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(PAGE).expect("alloc backing");
    // +0x00: `syscall; syscall`
    // +0x10: `jmp rax` (`ff e0`) -> Ring-3 indirect branch to supervisor VA
    write_bytes(backing.base, 0x00, &[0x0f, 0x05, 0x0f, 0x05]);
    write_bytes(backing.base, 0x10, &[0xff, 0xe0]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    // 1. Trigger `Exit::Syscall` so the vCPU is parked at `LSTAR_SYSRET_VA` (`at_sysret_stub == true`).
    let mut regs = X86_64::init_user_regs(code_va, code_va);
    regs.rax = 39;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("initial syscall"),
        Exit::Syscall
    );

    // 2. Non-canonical `rip = 0x0000_8000_0000_0000` (CVE-2012-0217) immediately after syscall.
    regs.rip = 0x0000_8000_0000_0000;
    regs.rcx = 0x0000_8000_0000_0000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("non-canonical rip after syscall"),
        Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        })
    );

    // 3. Re-arm `at_sysret_stub == true` via a normal syscall, then set high-canonical
    //    supervisor VA `0xffff_8000_0000_1000` (Ring-0 stub page): must NEVER execute
    //    via `sysretq` in Ring 0; must enter Ring 3 and fault `#PF(EXEC)` on `U/S = 0`.
    regs.rip = code_va;
    regs.rax = 39;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("re-arm syscall"),
        Exit::Syscall
    );

    let high_canonical = 0xffff_8000_0000_1000u64;
    regs.rip = high_canonical;
    regs.rcx = high_canonical;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("high-canonical rip after syscall"),
        Exit::Fault {
            addr: high_canonical,
            access: Access::EXEC,
        }
    );

    // 4. Also verify a live Ring-3 `jmp rax` into the Ring-0 stub page faults `#PF(EXEC)`
    //    via hardware `U/S = 0` page protection.
    regs.rip = code_va + 0x10;
    regs.rax = high_canonical;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("ring-3 jmp to supervisor stub"),
        Exit::Fault {
            addr: high_canonical,
            access: Access::EXEC,
        }
    );

    // 5. Confirm the vCPU remains healthy and can resume normal user execution.
    regs.rip = code_va + 2;
    regs.rax = 60;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("normal syscall after CVE check"),
        Exit::Syscall
    );
    assert_eq!(X86_64::syscall_nr(&regs), 60);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_rflags_sanitization_strips_privileged_bits_and_blocks_port_io() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(2 * PAGE).expect("alloc backing");

    // +0x00: `pushfq; pop r12; syscall` (observe actual Ring-3 hardware RFLAGS)
    write_bytes(backing.base, 0x00, &[0x9c, 0x41, 0x5c, 0x0f, 0x05]);
    // +0x10: `out 0x80, al` -> must `#GP` in Ring 3 even if caller requested IOPL=3
    write_bytes(backing.base, 0x10, &[0xe6, 0x80]);
    // +0x20: `in al, 0x80` -> must `#GP` in Ring 3 even if caller requested IOPL=3
    write_bytes(backing.base, 0x20, &[0xe4, 0x80]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let stack_va = 0x0050_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(stack_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let forbidden_bits = eflags::IOPL
        | eflags::NT
        | eflags::VM
        | eflags::VIF
        | eflags::VIP
        | (1 << 3)
        | (1 << 5)
        | (1 << 15)
        | (0xffff_ffffu64 << 32);

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    regs.eflags = eflags::CF | forbidden_bits; // deliberately omit FIXED/IF too

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run pushfq"),
        Exit::Syscall
    );
    let observed = regs.r12;
    assert_eq!(
        observed & forbidden_bits,
        0,
        "privileged/reserved RFLAGS bits must be stripped (got 0x{observed:016x})"
    );
    assert_eq!(
        observed & (eflags::FIXED | eflags::IF | eflags::CF),
        eflags::FIXED | eflags::IF | eflags::CF,
        "FIXED, IF, and allowed user flags must be preserved"
    );

    // Ring-3 `out 0x80, al` with IOPL=3 requested must trap `#GP` -> `SIGSEGV`.
    regs.rip = code_va + 0x10;
    regs.eflags = eflags::DEFAULT_USER_EFLAGS | eflags::IOPL | eflags::VM | eflags::NT;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("ring3 out #GP"),
        Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        })
    );

    // Ring-3 `in al, 0x80` with IOPL=3 requested must trap `#GP` -> `SIGSEGV`.
    regs.rip = code_va + 0x20;
    regs.eflags = eflags::DEFAULT_USER_EFLAGS | eflags::IOPL;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("ring3 in #GP"),
        Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        })
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_gs_base_read_write_and_preservation_across_syscalls_and_faults() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // Page 0:
    //   0: mov r12, qword ptr gs:[0]   ; 65 4c 8b 24 25 00 00 00 00  (9 bytes)
    //   9: mov qword ptr gs:[8], r12   ; 65 4c 89 24 25 08 00 00 00  (9 bytes)
    //  18: syscall                     ; 0f 05                       (2 bytes -> +20)
    //  20: mov rax, [rdi]              ; 48 8b 07                    (3 bytes -> #PF at +20)
    //  23: mov r13, qword ptr gs:[8]   ; 65 4c 8b 2c 25 08 00 00 00  (9 bytes)
    //  32: syscall                     ; 0f 05                       (2 bytes -> +34)
    let code: &[u8] = &[
        0x65, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r12, gs:[0]
        0x65, 0x4c, 0x89, 0x24, 0x25, 0x08, 0x00, 0x00, 0x00, // mov gs:[8], r12
        0x0f, 0x05, // syscall #1
        0x48, 0x8b, 0x07, // mov rax, [rdi] (#PF)
        0x65, 0x4c, 0x8b, 0x2c, 0x25, 0x08, 0x00, 0x00, 0x00, // mov r13, gs:[8]
        0x0f, 0x05, // syscall #2
    ];
    write_bytes(backing.base, 0, code);

    let gs_magic = 0xfeed_face_c0de_1234u64;
    write_u64(backing.base, PAGE, gs_magic);
    write_u64(backing.base, PAGE + 8, 0);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let gs_va = 0x0050_0000u64;
    let fs_va = 0x0060_0000u64;
    let fault_va = 0x0070_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(gs_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map gs page");
    kvm.map(
        space,
        GuestRange::new(fs_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map fs page");

    let mut regs = X86_64::init_user_regs(code_va, fs_va + PAGE_SIZE - 8);
    regs.fs_base = fs_va;
    regs.gs_base = gs_va;
    regs.rdi = fault_va;

    // 1. Syscall #1: verifies %gs read and write + preserved fs_base/gs_base.
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("gs syscall #1"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, gs_magic);
    assert_eq!(read_u64(backing.base, PAGE + 8), gs_magic);
    assert_eq!(regs.gs_base, gs_va);
    assert_eq!(regs.fs_base, fs_va);
    assert_eq!(regs.rip, code_va + 20);

    // 2. `#PF` slow path (invokes `ioctl_get_sregs`): verifies fs_base/gs_base preserved.
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("gs fault"),
        Exit::Fault {
            addr: fault_va,
            access: Access::READ,
        }
    );
    assert_eq!(regs.gs_base, gs_va);
    assert_eq!(regs.fs_base, fs_va);
    assert_eq!(regs.rip, code_va + 20);

    // 3. Skip faulting load and verify %gs:[8] still reads back cleanly across syscall #2.
    regs.rip = code_va + 23;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("gs syscall #2"),
        Exit::Syscall
    );
    assert_eq!(regs.r13, gs_magic);
    assert_eq!(regs.gs_base, gs_va);
    assert_eq!(regs.fs_base, fs_va);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_set_fp_state_sanitizes_invalid_upper_mxcsr_bits() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let backing = host.alloc_backing(PAGE).expect("alloc backing");
    // `paddq xmm0, xmm1; syscall`
    write_bytes(backing.base, 0, &[0x66, 0x0f, 0xd4, 0xc1, 0x0f, 0x05]);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let mut fp_in = FpState::default_user();
    fp_in.mxcsr = 0xffff_ffff;
    fp_in.mxcsr_mask = 0xffff_ffff;
    fp_in.xmm_space[0] = [0x0000_0001_0000_0002, 0x0000_0003_0000_0004];
    fp_in.xmm_space[1] = [0x0000_0010_0000_0020, 0x0000_0030_0000_0040];

    // Must sanitize upper reserved MXCSR bits instead of failing or #GP'ing in XRSTOR.
    kvm.set_fp_state(vcpu, &fp_state_to_image(&kvm, &fp_in))
        .expect("set_fp_state with invalid upper MXCSR bits must sanitize");

    let mut out_before = vec![0u8; kvm.caps().fp_state.size as usize];
    kvm.get_fp_state(vcpu, &mut out_before)
        .expect("get_fp_state before run");
    let fp_before = fp_state_from_image(&out_before);
    assert_ne!(fp_before.mxcsr_mask, 0);
    assert_eq!(
        fp_before.mxcsr & !fp_before.mxcsr_mask,
        0,
        "reserved MXCSR bits outside hardware mxcsr_mask ({:#010x}) must be stripped (got {:#010x})",
        fp_before.mxcsr_mask,
        fp_before.mxcsr
    );
    assert_ne!(fp_before.mxcsr, 0xffff_ffff);
    assert_eq!(fp_before.xmm_space[0], fp_in.xmm_space[0]);

    let mut regs = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("run SSE after mxcsr sanitize"),
        Exit::Syscall
    );

    let mut out_after = vec![0u8; kvm.caps().fp_state.size as usize];
    kvm.get_fp_state(vcpu, &mut out_after)
        .expect("get_fp_state after run");
    let fp_after = fp_state_from_image(&out_after);
    assert_eq!(
        fp_after.xmm_space[0],
        [0x0000_0011_0000_0022, 0x0000_0033_0000_0044]
    );
    assert_eq!(fp_after.mxcsr & !fp_after.mxcsr_mask, 0);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_multi_space_isolation_recycling_and_concurrent_destroy_stress() {
    // Also exercise isolated `BackingRegistry` + `KvmPlatform::with_registry` + `registry()`.
    let registry = Arc::new(BackingRegistry::new());
    let kvm = match KvmPlatform::with_registry(Arc::clone(&registry)) {
        Ok(p) => Arc::new(p),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            return;
        }
        Err(e) => panic!("unexpected KvmPlatform::with_registry error: {e:?}"),
    };
    assert!(Arc::ptr_eq(kvm.registry(), &registry));

    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // +0x00: `mov rax, [rdi]; syscall`
    write_bytes(backing.base, 0x00, &[0x48, 0x8b, 0x07, 0x0f, 0x05]);
    // +0x10: `jmp .` (infinite spin for concurrent destroy stress)
    write_bytes(backing.base, 0x10, &[0xeb, 0xfe]);
    write_u64(backing.base, PAGE, 0xaaaa_1111_2222_3333);
    write_u64(backing.base, 2 * PAGE, 0xbbbb_4444_5555_6666);

    let code_va = 0x0040_0000u64;
    let data_va = 0x0050_0000u64;

    // Part A: Multi-SpaceId isolation on the same vCPU and same guest VA.
    let space_a = kvm.new_address_space().expect("space_a");
    let space_b = kvm.new_address_space().expect("space_b");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("vcpu");

    for (space, data_off) in [(space_a, PAGE_SIZE), (space_b, 2 * PAGE_SIZE)] {
        kvm.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        kvm.map(
            space,
            GuestRange::new(data_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: data_off,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        )
        .expect("map data");
    }

    for _ in 0..8 {
        let mut regs_a = X86_64::init_user_regs(code_va, code_va);
        regs_a.rdi = data_va;
        assert_eq!(
            kvm.run(vcpu, space_a, &mut regs_a).expect("run a"),
            Exit::Syscall
        );
        assert_eq!(regs_a.rax, 0xaaaa_1111_2222_3333);

        let mut regs_b = X86_64::init_user_regs(code_va, code_va);
        regs_b.rdi = data_va;
        assert_eq!(
            kvm.run(vcpu, space_b, &mut regs_b).expect("run b"),
            Exit::Syscall
        );
        assert_eq!(regs_b.rax, 0xbbbb_4444_5555_6666);
    }

    kvm.destroy_address_space(space_a).expect("destroy space_a");
    kvm.destroy_address_space(space_b).expect("destroy space_b");

    // Part B: Page-table recycling across 64 create/map/run/destroy iterations.
    for iter in 0..64u64 {
        let s = kvm.new_address_space().expect("recycle space");
        kvm.map(
            s,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map recycle code");
        let off = if iter % 2 == 0 {
            PAGE_SIZE
        } else {
            2 * PAGE_SIZE
        };
        kvm.map(
            s,
            GuestRange::new(data_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: off,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        )
        .expect("map recycle data");

        let mut regs = X86_64::init_user_regs(code_va, code_va);
        regs.rdi = data_va;
        assert_eq!(
            kvm.run(vcpu, s, &mut regs).expect("run recycle"),
            Exit::Syscall
        );
        let expect = if iter % 2 == 0 {
            0xaaaa_1111_2222_3333
        } else {
            0xbbbb_4444_5555_6666
        };
        assert_eq!(regs.rax, expect);
        kvm.destroy_address_space(s).expect("destroy recycle space");
    }

    // Part C: Concurrent `destroy_address_space()` racing with active `run()`
    // followed immediately by recycling page tables into a fresh space.
    for _ in 0..8 {
        let s_victim = kvm.new_address_space().expect("victim space");
        kvm.map(
            s_victim,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map victim spin");

        let started = Arc::new(AtomicBool::new(false));
        let started_t = Arc::clone(&started);
        let kvm_t = Arc::clone(&kvm);
        let runner = std::thread::spawn(move || {
            let mut r = X86_64::init_user_regs(code_va + 0x10, code_va);
            started_t.store(true, Ordering::Release);
            kvm_t.run(vcpu, s_victim, &mut r)
        });

        while !started.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(5));

        kvm.destroy_address_space(s_victim)
            .expect("concurrent destroy_address_space");

        // Immediately allocate & use a new space (reuses recycled page-table pages!).
        let s_fresh = kvm.new_address_space().expect("fresh space after destroy");
        kvm.map(
            s_fresh,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map fresh code");
        kvm.map(
            s_fresh,
            GuestRange::new(data_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: PAGE_SIZE,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        )
        .expect("map fresh data");

        let res = runner.join().expect("join victim runner");
        assert!(
            matches!(res, Err(PlatformError::InvalidArgument) | Ok(Exit::Kicked)),
            "expected InvalidArgument or Kicked after concurrent destroy_address_space, got {res:?}"
        );

        let mut regs = X86_64::init_user_regs(code_va, code_va);
        regs.rdi = data_va;
        assert_eq!(
            kvm.run(vcpu, s_fresh, &mut regs)
                .expect("run fresh space on recycled page tables"),
            Exit::Syscall
        );
        assert_eq!(regs.rax, 0xaaaa_1111_2222_3333);
        kvm.destroy_address_space(s_fresh).expect("destroy fresh");
    }

    // Part D: Concurrent `destroy_vcpu()` racing with active `run()` + immediate `new_vcpu()`
    // recycling its Slot-0 GDT/TSS/stack page.
    let s_spin = kvm.new_address_space().expect("spin space");
    kvm.map(
        s_spin,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map spin code");
    kvm.map(
        s_spin,
        GuestRange::new(data_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map spin data");

    for _ in 0..8 {
        let v_victim = kvm.new_vcpu(&VcpuConfig::default()).expect("victim vcpu");
        let started = Arc::new(AtomicBool::new(false));
        let started_t = Arc::clone(&started);
        let kvm_t = Arc::clone(&kvm);
        let runner = std::thread::spawn(move || {
            let mut r = X86_64::init_user_regs(code_va + 0x10, code_va);
            started_t.store(true, Ordering::Release);
            kvm_t.run(v_victim, s_spin, &mut r)
        });

        while !started.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(5));

        kvm.destroy_vcpu(v_victim).expect("concurrent destroy_vcpu");
        let v_reused = kvm.new_vcpu(&VcpuConfig::default()).expect("reused vcpu");

        let res = runner.join().expect("join destroyed vcpu runner");
        assert!(
            matches!(res, Ok(Exit::Kicked) | Err(PlatformError::InvalidArgument)),
            "expected Kicked or InvalidArgument after concurrent destroy_vcpu, got {res:?}"
        );

        let mut regs = X86_64::init_user_regs(code_va, code_va);
        regs.rdi = data_va;
        assert_eq!(
            kvm.run(v_reused, s_spin, &mut regs)
                .expect("run reused vcpu"),
            Exit::Syscall
        );
        assert_eq!(regs.rax, 0xaaaa_1111_2222_3333);
        kvm.destroy_vcpu(v_reused).expect("destroy reused vcpu");
    }

    // Part E: Verify `BackingSlot` reclamation after `unmap` + `Host::release_region()`
    // (no dangling HVA alias and bounded memslot count).
    kvm.destroy_address_space(s_spin).expect("destroy spin");
    kvm.destroy_vcpu(vcpu).expect("destroy vcpu");
    host.release_region(backing.id).expect("release backing");

    // Mapping a fresh backing triggers reclamation of the unmapped, released slot.
    let backing2 = host.alloc_backing(PAGE).expect("alloc backing2");
    // `mov rax, 0x1337; syscall`
    write_bytes(
        backing2.base,
        0,
        &[0x48, 0xc7, 0xc0, 0x37, 0x13, 0x00, 0x00, 0x0f, 0x05],
    );
    let s_after = kvm.new_address_space().expect("space after release");
    kvm.map(
        s_after,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing2.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map backing2");
    assert_eq!(
        kvm.backing_memslot_count(),
        1,
        "released & unmapped backing slot must be reclaimed"
    );

    // Regression: calling `map()` with a destroyed/invalid `SpaceId` on a still-mapped
    // backing must NOT double-decrement `mapped_pages` or prematurely reclaim the live slot.
    for _ in 0..2 {
        assert_eq!(
            kvm.map(
                s_spin,
                GuestRange::new(code_va, PAGE_SIZE),
                MapSource::Extents(ExtentRun {
                    region: backing2.id,
                    offset: 0,
                    len: PAGE_SIZE,
                }),
                Prot::READ.union(Prot::EXEC),
            ),
            Err(PlatformError::InvalidArgument)
        );
    }
    host.release_region(backing2.id).expect("release backing2");
    let backing3 = host.alloc_backing(PAGE).expect("alloc backing3");
    let s_other = kvm.new_address_space().expect("space other");
    kvm.map(
        s_other,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing3.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map backing3");
    assert_eq!(
        kvm.backing_memslot_count(),
        2,
        "backing2 is still live in s_after and must not be reclaimed after failed invalid-space map"
    );
    let v_check = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(810),
            cpu_features: Default::default(),
        })
        .expect("v_check");
    let mut regs = X86_64::init_user_regs(code_va, code_va);
    assert_eq!(
        kvm.run(v_check, s_after, &mut regs)
            .expect("run live backing2 in s_after"),
        Exit::Syscall
    );
    assert_eq!(regs.rax, 0x1337);

    kvm.destroy_vcpu(v_check).expect("destroy v_check");
    kvm.destroy_address_space(s_after).expect("destroy s_after");
    kvm.destroy_address_space(s_other).expect("destroy s_other");
    host.release_region(backing3.id).expect("release backing3");
}
