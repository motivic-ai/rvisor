use super::*;

fn cpuid_entry(
    function: u32,
    index: u32,
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
) -> KvmCpuidEntry2 {
    KvmCpuidEntry2 {
        function,
        index,
        flags: 0,
        eax,
        ebx,
        ecx,
        edx,
        padding: [0; 3],
    }
}

fn synthetic_supported_cpuid() -> Vec<KvmCpuidEntry2> {
    let full_xcr0 = XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512;
    vec![
        cpuid_entry(
            0x0000_0000,
            0,
            0x0d,
            u32::from_le_bytes(*b"Genu"),
            u32::from_le_bytes(*b"ntel"),
            u32::from_le_bytes(*b"ineI"),
        ),
        cpuid_entry(
            0x0000_0001,
            0,
            0,
            8 << 8, // clflush_size = 8 (64 bytes)
            CPUID_LEAF1_ECX_XSAVE | CPUID_LEAF1_ECX_OSXSAVE | CPUID_LEAF1_ECX_AVX_DEPS | (1 << 20), // SSE4.2
            REQUIRED_LEAF1_EDX,
        ),
        cpuid_entry(
            0x0000_0007,
            0,
            1,
            CPUID_LEAF7_EBX_ALWAYS_STRIP
                | CPUID_LEAF7_EBX_AVX_DEPS
                | CPUID_LEAF7_EBX_AVX512_DEPS
                | (1 << 3), // BMI1
            CPUID_LEAF7_ECX_ALWAYS_STRIP | CPUID_LEAF7_ECX_AVX_DEPS | CPUID_LEAF7_ECX_AVX512_DEPS,
            CPUID_LEAF7_EDX_ALWAYS_STRIP | CPUID_LEAF7_EDX_AVX512_DEPS,
        ),
        cpuid_entry(
            0x0000_0007,
            1,
            CPUID_LEAF7_1_EAX_ALWAYS_STRIP
                | CPUID_LEAF7_1_EAX_AVX_DEPS
                | CPUID_LEAF7_1_EAX_AVX512_DEPS,
            0,
            0,
            CPUID_LEAF7_1_EDX_ALWAYS_STRIP | CPUID_LEAF7_1_EDX_AVX_DEPS,
        ),
        cpuid_entry(
            0x0000_000d,
            0,
            full_xcr0 as u32,
            2688,
            2688,
            (full_xcr0 >> 32) as u32,
        ),
        cpuid_entry(0x0000_000d, 1, 0xf, 2688, 0xdead, 0xbeef),
        cpuid_entry(0x0000_000d, 2, 256, 576, 0, 0), // YMM
        cpuid_entry(0x0000_000d, 5, 64, 1088, 0, 0), // opmask
        cpuid_entry(0x0000_000d, 6, 512, 1152, 0, 0), // ZMM_Hi256
        cpuid_entry(0x0000_000d, 7, 1024, 1664, 0, 0), // Hi16_ZMM
        cpuid_entry(
            0x8000_0001,
            0,
            0,
            0,
            CPUID_EXT1_ECX_AVX_DEPS | (1 << 5),
            REQUIRED_EXT1_EDX,
        ),
        cpuid_entry(0x8000_0008, 0, 46 | (48 << 8), 0, 0, 0),
    ]
}

fn find_entry(entries: &[KvmCpuidEntry2], func: u32, idx: u32) -> Option<&KvmCpuidEntry2> {
    entries
        .iter()
        .find(|e| e.function == func && e.index == idx)
}

#[test]
fn xsave_sizes_compute_standard_compacted_and_saturate() {
    let supported = vec![
        // Component 2 (YMM): size 256, offset 576, unaligned.
        cpuid_entry(0x0000_000d, 2, 256, 576, 0, 0),
        // Component 5 (opmask): size 64, offset 1088, 64-byte aligned in compacted format.
        cpuid_entry(0x0000_000d, 5, 64, 1088, 1 << 1, 0),
        // Component 6: non-64-multiple size 10, followed by aligned component 7.
        cpuid_entry(0x0000_000d, 6, 10, 1200, 0, 0),
        cpuid_entry(0x0000_000d, 7, 32, 1280, 1 << 1, 0),
    ];

    assert_eq!(
        xsave_size_for_mask(&supported, XFEATURE_MASK_FPSSE),
        XSTATE_MIN_SIZE as u32
    );
    assert_eq!(
        xsave_size_for_mask(&supported, XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM),
        576 + 256
    );
    // Compacted: 576 + 256 = 832 (already 64-aligned) + 64 = 896 + 10 = 906 -> align64 -> 960 + 32 = 992.
    let mask = XFEATURE_MASK_FPSSE
        | XFEATURE_MASK_YMM
        | XFEATURE_MASK_OPMASK
        | XFEATURE_MASK_ZMM_HI256
        | XFEATURE_MASK_HI16_ZMM;
    assert_eq!(xsave_compacted_size_for_mask(&supported, mask), 992);

    // Overflowing component size saturates cleanly without panicking.
    let huge = vec![
        cpuid_entry(0x0000_000d, 2, u32::MAX - 10, 576, 0, 0),
        cpuid_entry(0x0000_000d, 5, 64, 1088, 1 << 1, 0),
    ];
    let compacted = xsave_compacted_size_for_mask(
        &huge,
        XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_OPMASK,
    );
    assert_eq!(compacted, u32::MAX);
}

#[test]
fn build_vcpu_cpuid_strips_disallowed_bits_and_sweeps_dependencies() {
    let supported = synthetic_supported_cpuid();
    let full_xcr0 = XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512;
    let xsave = HostXsave::for_test(2688, full_xcr0);

    // Default (unmasked) build: strips FSGSBASE/MPX/PKU/AMX/AVX10/APX, preserves AVX + AVX-512, sets APIC ID.
    let (entries, enable_osxsave, guest_xcr0) =
        build_vcpu_cpuid(&supported, &xsave, &CpuFeatures::default(), 5);
    assert!(enable_osxsave);
    assert_eq!(guest_xcr0, full_xcr0);
    assert_eq!(find_entry(&entries, 1, 0).unwrap().ebx >> 24, 5);
    let l7 = find_entry(&entries, 7, 0).unwrap();
    assert_eq!(l7.ebx & CPUID_LEAF7_EBX_ALWAYS_STRIP, 0);
    assert_eq!(l7.ecx & CPUID_LEAF7_ECX_ALWAYS_STRIP, 0);
    assert_eq!(l7.edx & CPUID_LEAF7_EDX_ALWAYS_STRIP, 0);
    assert_ne!(l7.ebx & CPUID_LEAF7_EBX_AVX512F, 0);

    // Masking off AVX512F keeps AVX/YMM while sweeping AVX-512 bits and leaf 0xD subleaves 5..=7.
    let mut no_avx512 = extract_cpu_features(&supported, &xsave);
    no_avx512.leaf7_ebx &= !CPUID_LEAF7_EBX_AVX512F;
    let (entries, enable_osxsave, guest_xcr0) = build_vcpu_cpuid(&supported, &xsave, &no_avx512, 0);
    assert!(enable_osxsave);
    assert_eq!(guest_xcr0, XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM);
    let l7 = find_entry(&entries, 7, 0).unwrap();
    assert_eq!(l7.ebx & CPUID_LEAF7_EBX_AVX512_DEPS, 0);
    assert_eq!(l7.ecx & CPUID_LEAF7_ECX_AVX512_DEPS, 0);
    assert_eq!(l7.edx & CPUID_LEAF7_EDX_AVX512_DEPS, 0);
    assert_ne!(l7.ebx & CPUID_LEAF7_EBX_AVX2, 0);
    assert!(find_entry(&entries, 0xd, 2).is_some());
    assert!(find_entry(&entries, 0xd, 5).is_none());

    // Masking off AVX sweeps FMA/F16C/AVX2/ext1 AVX deps and reduces guest_xcr0 to FPSSE.
    let mut no_avx = extract_cpu_features(&supported, &xsave);
    no_avx.leaf1_ecx &= !CPUID_LEAF1_ECX_AVX;
    let (entries, enable_osxsave, guest_xcr0) = build_vcpu_cpuid(&supported, &xsave, &no_avx, 0);
    assert!(enable_osxsave);
    assert_eq!(guest_xcr0, XFEATURE_MASK_FPSSE);
    assert_eq!(
        find_entry(&entries, 1, 0).unwrap().ecx & CPUID_LEAF1_ECX_AVX_DEPS,
        0
    );
    assert_eq!(
        find_entry(&entries, 0x8000_0001, 0).unwrap().ecx & CPUID_EXT1_ECX_AVX_DEPS,
        0
    );
    assert!(find_entry(&entries, 0xd, 2).is_none());

    // Masking off XSAVE removes leaf 0xD completely and preserves mandatory architectural EDX bits.
    let mut no_xsave = extract_cpu_features(&supported, &xsave);
    no_xsave.leaf1_ecx &= !CPUID_LEAF1_ECX_XSAVE;
    no_xsave.leaf1_edx = 0;
    no_xsave.ext_leaf1_edx = 0;
    let (entries, enable_osxsave, guest_xcr0) = build_vcpu_cpuid(&supported, &xsave, &no_xsave, 0);
    assert!(!enable_osxsave);
    assert_eq!(guest_xcr0, XFEATURE_MASK_FPSSE);
    assert!(entries.iter().all(|e| e.function != 0x0000_000d));
    assert_eq!(
        find_entry(&entries, 1, 0).unwrap().edx & REQUIRED_LEAF1_EDX,
        REQUIRED_LEAF1_EDX
    );
    assert_eq!(
        find_entry(&entries, 0x8000_0001, 0).unwrap().edx & REQUIRED_EXT1_EDX,
        REQUIRED_EXT1_EDX
    );
}

#[test]
fn extract_cpu_features_populates_vendor_leaves_and_address_widths() {
    let supported = synthetic_supported_cpuid();
    let full_xcr0 = XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512;
    let xsave = HostXsave::for_test(2688, full_xcr0);

    let f = extract_cpu_features(&supported, &xsave);
    assert_eq!(&f.vendor_id, b"GenuineIntel");
    assert_eq!(f.clflush_size, 8);
    assert_eq!(f.xcr0, full_xcr0);
    assert_eq!(f.phys_addr_bits, 46);
    assert_eq!(f.virt_addr_bits, 48);
    assert_eq!(f.leaf7_ebx & CPUID_LEAF7_EBX_ALWAYS_STRIP, 0);
    assert_ne!(f.leaf7_ebx & CPUID_LEAF7_EBX_AVX512F, 0);
}
