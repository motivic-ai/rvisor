use crate::x86_64::*;

#[test]
fn x86_64_guest_view_strips_privileged_and_unmanaged_bits_and_preserves_isa() {
    // Synthetic host with both Ring-3 ISA features (SSE2, AVX, AVX2, AVX-512,
    // SHA, AES, FSGSBASE, RDTSCP) and privileged/hypervisor/unmanaged bits
    // (VMX, SMX, X2APIC, HYPERVISOR, APIC, MTRR, PAT, SGX, SMEP, SMAP, INVPCID,
    // MPX, UMIP, PKU, OSPKE, PKS, LA57, AMX, MD_CLEAR, IBRS/STIBP/SSBD, SVM).
    let host = CpuFeatures {
        vendor_id: *b"GenuineIntel",
        leaf1_ecx: cpuid_guest::LEAF1_ECX
            | (1 << 5)  // VMX
            | (1 << 6)  // SMX
            | (1 << 21) // X2APIC
            | (1 << 31), // HYPERVISOR
        leaf1_edx: cpuid_guest::LEAF1_EDX
            | (1 << 9)  // APIC
            | (1 << 12) // MTRR
            | (1 << 16), // PAT
        leaf7_ebx: cpuid_guest::LEAF7_EBX
            | (1 << 2)  // SGX
            | (1 << 7)  // SMEP
            | (1 << 10) // INVPCID
            | (1 << 14) // MPX
            | (1 << 20), // SMAP
        leaf7_ecx: cpuid_guest::LEAF7_ECX
            | (1 << 2)  // UMIP
            | (1 << 3)  // PKU
            | (1 << 4)  // OSPKE
            | (1 << 16) // LA57
            | (1 << 31), // PKS
        leaf7_edx: cpuid_guest::LEAF7_EDX
            | (1 << 10) // MD_CLEAR
            | (1 << 22) // AMX_BF16
            | (1 << 24) // AMX_TILE
            | (1 << 25) // AMX_INT8
            | (1 << 26) // IBRS/IBPB
            | (1 << 27) // STIBP
            | (1 << 31), // SSBD
        leaf7_1_eax: cpuid_guest::LEAF7_1_EAX | (1 << 21), // AMX_FP16
        ext_leaf1_ecx: cpuid_guest::EXT_LEAF1_ECX | (1 << 2), // SVM
        ext_leaf1_edx: cpuid_guest::EXT_LEAF1_EDX | (1 << 26), // PDPE1GB
        phys_addr_bits: 46,
        virt_addr_bits: 48,
        clflush_size: 8,
        _pad: 0xaa,
        xcr0: cpuid_guest::XCR0 | (1 << 9) | (1 << 17) | (1 << 18), // PKRU + AMX XTILE
        reserved: [0x1111_2222, 0x3333_4444],
    };

    let view = host.guest_view();
    // Zeroes vendor_id, _pad, and reserved for deterministic padding-free hashing.
    assert_eq!(view.vendor_id, [0; 12]);
    assert_eq!(view._pad, 0);
    assert_eq!(view.reserved, [0; 2]);

    // Preserves allowed Ring-3 ISA bits and strips everything outside cpuid_guest.
    assert_eq!(view.leaf1_ecx, cpuid_guest::LEAF1_ECX);
    assert_eq!(view.leaf1_edx, cpuid_guest::LEAF1_EDX);
    assert_eq!(view.leaf7_ebx, cpuid_guest::LEAF7_EBX);
    assert_eq!(view.leaf7_ecx, cpuid_guest::LEAF7_ECX);
    assert_eq!(view.leaf7_edx, cpuid_guest::LEAF7_EDX);
    assert_eq!(view.leaf7_1_eax, cpuid_guest::LEAF7_1_EAX);
    assert_eq!(view.ext_leaf1_ecx, cpuid_guest::EXT_LEAF1_ECX);
    assert_eq!(view.ext_leaf1_edx, cpuid_guest::EXT_LEAF1_EDX);
    assert_eq!(view.xcr0, cpuid_guest::XCR0);

    // Specifically verify stripped bits are clear.
    assert_eq!(
        view.leaf1_ecx & ((1 << 5) | (1 << 6) | (1 << 21) | (1 << 31)),
        0
    );
    assert_eq!(
        view.leaf7_ebx & ((1 << 2) | (1 << 7) | (1 << 10) | (1 << 14) | (1 << 20)),
        0
    );
    assert_eq!(
        view.leaf7_ecx & ((1 << 2) | (1 << 3) | (1 << 4) | (1 << 16) | (1 << 31)),
        0
    );
    assert_eq!(
        view.leaf7_edx & ((1 << 10) | (1 << 22) | (1 << 24) | (1 << 25) | (1 << 26)),
        0
    );
    assert_eq!(view.ext_leaf1_ecx & (1 << 2), 0);

    // Preserves SSE2, AVX2, AVX-512F, and geometry.
    assert_ne!(view.leaf1_edx & (1 << 26), 0); // SSE2
    assert_ne!(view.leaf7_ebx & (1 << 5), 0); // AVX2
    assert_ne!(view.leaf7_ebx & (1 << 16), 0); // AVX512F
    assert_eq!(view.phys_addr_bits, 46);
    assert_eq!(view.virt_addr_bits, 48);
    assert_eq!(view.clflush_size, 8);

    // Idempotence and superset invariant.
    assert_eq!(view.guest_view(), view);
    assert!(host.is_superset_of(&view));

    // Another host differing only in vendor_id and hidden bits satisfies `view`.
    let mut peer = host;
    peer.vendor_id = *b"AuthenticAMD";
    peer.leaf1_ecx &= !((1 << 5) | (1 << 31));
    peer.leaf7_ecx &= !((1 << 3) | (1 << 4));
    peer.reserved = [0; 2];
    assert!(peer.is_superset_of(&view));
    assert_eq!(peer.guest_view(), view);

    // Missing a visible ISA bit or mismatched clflush_size fails `is_superset_of`.
    let mut weaker = peer;
    weaker.leaf7_ebx &= !(1 << 5); // drop AVX2
    assert!(!weaker.is_superset_of(&view));
    let mut diff_clflush = peer;
    diff_clflush.clflush_size = 16;
    assert!(!diff_clflush.is_superset_of(&view));
}

#[test]
fn x86_64_guest_view_enforces_xcr0_architectural_consistency() {
    // Without OSXSAVE, xcr0 must be cleared to 0.
    let no_osxsave = CpuFeatures {
        leaf1_ecx: cpuid_guest::LEAF1_ECX & !cpuid_guest::LEAF1_ECX_OSXSAVE,
        xcr0: cpuid_guest::XCR0,
        ..CpuFeatures::default()
    };
    let v = no_osxsave.guest_view();
    assert_eq!(v.xcr0, 0);
    assert_eq!(v.guest_view(), v);
    assert!(no_osxsave.is_superset_of(&v));

    // Without AVX in leaf1_ecx, YMM and AVX-512 bits are cleared from xcr0, leaving FPSSE.
    let no_avx = CpuFeatures {
        leaf1_ecx: cpuid_guest::LEAF1_ECX_OSXSAVE,
        xcr0: cpuid_guest::XCR0,
        ..CpuFeatures::default()
    };
    let v = no_avx.guest_view();
    assert_eq!(v.xcr0, XFEATURE_MASK_FPSSE);
    assert_eq!(v.guest_view(), v);
    assert!(no_avx.is_superset_of(&v));

    // Without YMM in xcr0, AVX-512 bits are cleared even if AVX is set in leaf1_ecx.
    let no_ymm = CpuFeatures {
        leaf1_ecx: cpuid_guest::LEAF1_ECX_OSXSAVE | cpuid_guest::LEAF1_ECX_AVX,
        xcr0: XFEATURE_MASK_FPSSE | XFEATURE_MASK_AVX512,
        ..CpuFeatures::default()
    };
    let v = no_ymm.guest_view();
    assert_eq!(v.xcr0, XFEATURE_MASK_FPSSE);
    assert_eq!(v.guest_view(), v);
    assert!(no_ymm.is_superset_of(&v));

    // Partial AVX-512 bits (missing HI16_ZMM) are cleared, leaving FPSSE | YMM.
    let partial_avx512 = CpuFeatures {
        leaf1_ecx: cpuid_guest::LEAF1_ECX_OSXSAVE | cpuid_guest::LEAF1_ECX_AVX,
        xcr0: XFEATURE_MASK_FPSSE
            | XFEATURE_MASK_YMM
            | XFEATURE_MASK_OPMASK
            | XFEATURE_MASK_ZMM_HI256,
        ..CpuFeatures::default()
    };
    let v = partial_avx512.guest_view();
    assert_eq!(v.xcr0, XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM);
    assert_eq!(v.guest_view(), v);
    assert!(partial_avx512.is_superset_of(&v));

    // All-ones input is deterministic, idempotent, and satisfied by itself.
    let all_ones = CpuFeatures {
        vendor_id: [0xff; 12],
        leaf1_ecx: u32::MAX,
        leaf1_edx: u32::MAX,
        leaf7_ebx: u32::MAX,
        leaf7_ecx: u32::MAX,
        leaf7_edx: u32::MAX,
        leaf7_1_eax: u32::MAX,
        ext_leaf1_ecx: u32::MAX,
        ext_leaf1_edx: u32::MAX,
        phys_addr_bits: 52,
        virt_addr_bits: 57,
        clflush_size: 8,
        _pad: 0xff,
        xcr0: u64::MAX,
        reserved: [u64::MAX; 2],
    };
    let v = all_ones.guest_view();
    assert_eq!(v.guest_view(), v);
    assert!(all_ones.is_superset_of(&v));
    // AVX512_IFMA (leaf 7.0 EBX bit 21) is preserved when AVX-512 is active.
    assert_ne!(v.leaf7_ebx & (1 << 21), 0);

    // Clearing OSXSAVE sweeps dependent AVX and AVX-512 CPUID bits as well as XCR0.
    let mut no_osx = all_ones;
    no_osx.leaf1_ecx &= !cpuid_guest::LEAF1_ECX_OSXSAVE;
    let v_no_osx = no_osx.guest_view();
    assert_eq!(v_no_osx.xcr0, 0);
    assert_eq!(v_no_osx.leaf1_ecx & (1 << 28), 0); // AVX
    assert_eq!(v_no_osx.leaf7_ebx & ((1 << 5) | (1 << 16) | (1 << 21)), 0); // AVX2, AVX512F, AVX512_IFMA
    assert_eq!(v_no_osx.guest_view(), v_no_osx);
    assert!(no_osx.is_superset_of(&v_no_osx));

    // Partial AVX-512 XCR0 sweeps AVX-512 CPUID bits (including AVX512_IFMA) while keeping AVX/AVX2.
    let mut no_512 = all_ones;
    no_512.xcr0 = XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM;
    let v_no_512 = no_512.guest_view();
    assert_eq!(v_no_512.xcr0, XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM);
    assert_ne!(v_no_512.leaf7_ebx & (1 << 5), 0); // AVX2 kept
    assert_eq!(v_no_512.leaf7_ebx & ((1 << 16) | (1 << 21)), 0); // AVX512F, AVX512_IFMA cleared
    assert_eq!(v_no_512.guest_view(), v_no_512);
    assert!(no_512.is_superset_of(&v_no_512));
}
