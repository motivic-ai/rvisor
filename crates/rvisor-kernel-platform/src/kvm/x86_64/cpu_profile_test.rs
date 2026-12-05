use super::super::machine_view;
use super::*;

fn synthetic_host_cpuid(tag: CpuGenTag, phys_bits: u8) -> Vec<KvmCpuidEntry2> {
    let profile = tag.profile();
    let (v_ebx, v_edx, v_ecx) = profile.vendor.leaf0_regs();
    let mut entries = vec![
        entry(0x0000_0000, 0, 0, 0x24, v_ebx, v_ecx, v_edx),
        entry(
            0x0000_0001,
            0,
            0,
            profile.signature_eax,
            8 << 8,
            profile.leaf1_ecx | L1_ECX_STRIP,
            profile.leaf1_edx | L1_EDX_STRIP,
        ),
        entry(
            0x0000_0007,
            0,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            2,
            profile.leaf7_0_ebx | L7_0_EBX_STRIP,
            profile.leaf7_0_ecx | L7_0_ECX_STRIP,
            profile.leaf7_0_edx | L7_0_EDX_STRIP,
        ),
        entry(
            0x0000_0007,
            1,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            profile.leaf7_1_eax | L7_1_EAX_STRIP,
            0xdead_beef,
            0xcafe_babe,
            L7_1_EDX_STRIP,
        ),
        entry(
            0x0000_0007,
            2,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            0x1234,
            0,
            0,
            0,
        ),
        // PMU leaf 0x0a (must be stripped).
        entry(0x0000_000a, 0, 0, 0x0730_0404, 0x7f, 0x0f, 0x603),
        // x2APIC topology leaf 0x0b.
        entry(
            0x0000_000b,
            0,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            1,
            2,
            0x100,
            99,
        ),
        // XSAVE leaf 0x0d with MPX (3,4) and AMX (17,18) enabled on host.
        entry(
            0x0000_000d,
            0,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            (TAG_XCR0_MASK | (1 << 3) | (1 << 4) | (1 << 17) | (1 << 18)) as u32,
            11_008,
            11_008,
            0,
        ),
        entry(
            0x0000_000d,
            1,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            L0D_1_EAX_TAG | L0D_1_EAX_XFD,
            11_008,
            0x1800, // supervisor XSS bits (CET/LBR)
            0,
        ),
        entry(
            0x0000_000d,
            2,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            256,
            576,
            0,
            0,
        ),
        entry(
            0x0000_000d,
            3,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            64,
            960,
            0,
            0,
        ),
        entry(
            0x0000_000d,
            4,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            64,
            1024,
            0,
            0,
        ),
        entry(
            0x0000_000d,
            5,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            64,
            1088,
            0,
            0,
        ),
        entry(
            0x0000_000d,
            6,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            512,
            1152,
            0,
            0,
        ),
        entry(
            0x0000_000d,
            7,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            1024,
            1664,
            0,
            0,
        ),
        entry(
            0x0000_000d,
            17,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            64,
            2752,
            0,
            0,
        ),
        entry(
            0x0000_000d,
            18,
            KVM_CPUID_FLAG_SIGNIFIES_INDEX,
            8192,
            2816,
            0,
            0,
        ),
        // Leaves > 0x0d (RDT, SGX, PT, PCONFIG, LBR, AMX, V2 topology, AVX10) — all must be stripped.
        entry(0x0000_000f, 0, 0, 1, 2, 3, 4),
        entry(0x0000_0010, 0, 0, 1, 2, 3, 4),
        entry(0x0000_0012, 0, 0, 1, 2, 3, 4),
        entry(0x0000_0014, 0, 0, 1, 2, 3, 4),
        entry(0x0000_001b, 0, 0, 1, 2, 3, 4),
        entry(0x0000_001c, 0, 0, 1, 2, 3, 4),
        entry(0x0000_001d, 0, 0, 1, 2, 3, 4),
        entry(0x0000_001e, 0, 0, 1, 2, 3, 4),
        entry(0x0000_001f, 0, 0, 1, 2, 3, 99),
        entry(0x0000_0024, 0, 0, 1, 2, 3, 4),
        // KVM paravirt leaves with async-PF / poll-control / migration-control bits set.
        entry(
            0x4000_0000,
            0,
            0,
            0x4000_0001,
            u32::from_le_bytes(*b"KVMK"),
            u32::from_le_bytes(*b"VMKV"),
            u32::from_le_bytes(*b"M\0\0\0"),
        ),
        entry(
            0x4000_0001,
            0,
            0,
            KVM_PV_TAG_FEATURES | KVM_PV_STRIP,
            0,
            0,
            0,
        ),
        // Extended leaves.
        entry(0x8000_0000, 0, 0, 0x8000_0022, 0, 0, 0),
        entry(
            0x8000_0001,
            0,
            0,
            0,
            0,
            profile.ext1_ecx | EXT1_ECX_STRIP,
            profile.ext1_edx,
        ),
        entry(
            0x8000_0008,
            0,
            0,
            u32::from(phys_bits) | (57u32 << 8), // 57-bit linear address (LA57)
            0,
            0,
            0,
        ),
        // AMD PMU leaf 0x8000_0022 (must be stripped).
        entry(0x8000_0022, 0, 0, 3, 4, 1, 2),
    ];
    // For Ice Lake, remove leaf 7 subleaf 1 to verify Ice Lake does not require it.
    if tag == CpuGenTag::IntelIceLake {
        entries.retain(|e| !(e.function == 0x0000_0007 && e.index == 1));
    }
    entries
}

#[test]
fn tag_parse_display_and_wire_id_round_trip() {
    for tag in CpuGenTag::ALL {
        assert_eq!(CpuGenTag::parse(tag.as_str()), Some(tag));
        assert_eq!(tag.to_string(), tag.as_str());
        assert_eq!(CpuGenTag::from_wire_id(tag.wire_id()), Some(tag));
        assert_ne!(tag.wire_id(), 0);
    }
    assert_eq!(CpuGenTag::parse(""), None);
    assert_eq!(CpuGenTag::parse("intel-skylake"), None);
    assert_eq!(CpuGenTag::parse("arm64-v8.2"), None);
    assert_eq!(CpuGenTag::from_wire_id(0), None);
    assert_eq!(CpuGenTag::from_wire_id(5), None);
    assert_eq!(CpuGenTag::from_wire_id(255), None);
}

#[test]
fn vendor_scoping_and_strict_subset_monotonicity() {
    let icl = synthetic_host_cpuid(CpuGenTag::IntelIceLake, 46);
    assert_eq!(supported_cpu_tags(&icl), vec![CpuGenTag::IntelIceLake]);

    // Sapphire Rapids host satisfies BOTH intel-ice-lake and intel-sapphire-rapids, ZERO AMD tags.
    let spr = synthetic_host_cpuid(CpuGenTag::IntelSapphireRapids, 52);
    assert_eq!(
        supported_cpu_tags(&spr),
        vec![CpuGenTag::IntelIceLake, CpuGenTag::IntelSapphireRapids]
    );

    let zen4 = synthetic_host_cpuid(CpuGenTag::AmdZen4, 48);
    assert_eq!(supported_cpu_tags(&zen4), vec![CpuGenTag::AmdZen4]);

    // Zen 5 host satisfies BOTH amd-zen4 and amd-zen5, ZERO Intel tags.
    let zen5 = synthetic_host_cpuid(CpuGenTag::AmdZen5, 52);
    assert_eq!(
        supported_cpu_tags(&zen5),
        vec![CpuGenTag::AmdZen4, CpuGenTag::AmdZen5]
    );

    // Cross-vendor tag build is refused with Unsupported.
    assert_eq!(
        build_vcpu_cpuid(&spr, Some(CpuGenTag::AmdZen4), 0, 1, 0).err(),
        Some(PlatformError::Unsupported)
    );
    assert_eq!(
        build_vcpu_cpuid(&zen5, Some(CpuGenTag::IntelIceLake), 0, 1, 0).err(),
        Some(PlatformError::Unsupported)
    );

    // Insufficient host MAXPHYADDR rejects the tag.
    let spr_narrow = synthetic_host_cpuid(CpuGenTag::IntelSapphireRapids, 39);
    assert_eq!(supported_cpu_tags(&spr_narrow), Vec::new());
    let zen4_narrow = synthetic_host_cpuid(CpuGenTag::AmdZen4, 46);
    assert_eq!(supported_cpu_tags(&zen4_narrow), Vec::new());
}

#[test]
fn tagged_machine_view_is_invariant_across_host_kernel_upgrades() {
    // Host A: Sapphire Rapids on an older Linux kernel with minimal supported CPUID + MSRs.
    let host_a_cpuid = synthetic_host_cpuid(CpuGenTag::IntelSapphireRapids, 46);
    let host_a_msrs: Vec<u32> = TAG_CORE_MSRS.to_vec();

    // Host B: Sapphire Rapids on a newer Linux kernel with extra CPUID leaves/bits, wider
    // MAXPHYADDR (52 vs 46), and newly-added KVM MSRs (XFD, UMWAIT, TSX_CTRL, ASYNC_PF, etc.).
    let mut host_b_cpuid = synthetic_host_cpuid(CpuGenTag::IntelSapphireRapids, 52);
    host_b_cpuid.push(entry(0x0000_0029, 0, 0, 0xaaaa_bbbb, 0, 0, 0));
    host_b_cpuid.push(entry(0x8000_0026, 0, 0, 0x1111_2222, 0, 0, 0));
    let mut host_b_msrs = host_a_msrs.clone();
    host_b_msrs.extend_from_slice(&[
        0x0000_00e1, // IA32_UMWAIT_CONTROL
        0x0000_0122, // IA32_TSX_CTRL
        0x0000_01c4, // IA32_XFD
        0x0000_01c5, // IA32_XFD_ERR
        0x4b56_4d02, // MSR_KVM_ASYNC_PF_EN
        0x4b56_4d05, // MSR_KVM_POLL_CONTROL
        0x4b56_4d06, // MSR_KVM_ASYNC_PF_INT
    ]);

    let always_msrs = [0x2ff, 0x200, 0x201];
    let tsc_deadline = 1 << 24;

    for tag in [CpuGenTag::IntelIceLake, CpuGenTag::IntelSapphireRapids] {
        let mut cpuid_a = build_vcpu_cpuid(&host_a_cpuid, Some(tag), 0, 1, tsc_deadline).unwrap();
        let mut cpuid_b = build_vcpu_cpuid(&host_b_cpuid, Some(tag), 0, 4, tsc_deadline).unwrap();
        let msrs_a = tag_save_msrs(tag, &host_a_msrs, &always_msrs);
        let msrs_b = tag_save_msrs(tag, &host_b_msrs, &always_msrs);

        let view_a = machine_view::encode(&mut cpuid_a, &msrs_a, 4096);
        let view_b = machine_view::encode(&mut cpuid_b, &msrs_b, 4096);
        assert_eq!(
            view_a, view_b,
            "tagged machine_view must be byte-identical across host kernel upgrades for {tag}"
        );
    }
}

#[test]
fn sanitize_host_cpuid_strips_issue_1938_leaves_and_bits() {
    let raw = synthetic_host_cpuid(CpuGenTag::IntelSapphireRapids, 52);
    let sanitized = build_vcpu_cpuid(&raw, None, 3, 4, 1 << 24).unwrap();

    // Basic max leaf capped at <= 0x0d and no leaves > 0x0d or PMU leaves remain.
    let l0 = find_leaf(&sanitized, 0x0000_0000, 0).unwrap();
    assert!(l0.eax <= MAX_BASIC_LEAF);
    for forbidden_leaf in [
        0x0000_000a,
        0x0000_000f,
        0x0000_0010,
        0x0000_0012,
        0x0000_0014,
        0x0000_001b,
        0x0000_001c,
        0x0000_001d,
        0x0000_001e,
        0x0000_001f,
        0x0000_0024,
        0x8000_0022,
    ] {
        assert!(
            !sanitized.iter().any(|e| e.function == forbidden_leaf),
            "forbidden leaf {forbidden_leaf:#x} must be stripped"
        );
    }

    let l1 = find_leaf(&sanitized, 0x0000_0001, 0).unwrap();
    assert_eq!(l1.ebx >> 24, 3);
    assert_eq!(l1.ecx & L1_ECX_STRIP, 0);
    assert_ne!(l1.ecx & CPUID_1_ECX_HYPERVISOR, 0);
    assert_ne!(l1.ecx & (1 << 24), 0);
    assert_eq!(l1.edx & L1_EDX_STRIP, 0);

    let l7_0 = find_leaf(&sanitized, 0x0000_0007, 0).unwrap();
    assert_eq!(l7_0.eax, 1);
    assert_eq!(l7_0.ebx & L7_0_EBX_STRIP, 0);
    assert_eq!(l7_0.ecx & L7_0_ECX_STRIP, 0);
    assert_eq!(l7_0.edx & L7_0_EDX_STRIP, 0);
    // Native AVX-512 / Sapphire Rapids features are retained.
    assert_ne!(l7_0.ebx & L7_0_EBX_AVX512F, 0);
    assert_ne!(l7_0.edx & L7_0_EDX_AVX512_FP16, 0);

    let l7_1 = find_leaf(&sanitized, 0x0000_0007, 1).unwrap();
    assert_eq!(l7_1.eax & L7_1_EAX_STRIP, 0);
    assert_eq!(l7_1.edx & L7_1_EDX_STRIP, 0);
    assert_eq!((l7_1.ebx, l7_1.ecx), (0, 0));
    assert!(find_leaf(&sanitized, 0x0000_0007, 2).is_none());

    // Leaf 0x0d strips MPX (3,4) and AMX (17,18) and supervisor XSS, recomputing XSAVE size.
    let l0d_0 = find_leaf(&sanitized, 0x0000_000d, 0).unwrap();
    assert_eq!(l0d_0.eax, TAG_XCR0_MASK as u32);
    assert_eq!(l0d_0.ebx, TAG_XSAVE_STD_SIZE);
    assert_eq!(l0d_0.ecx, TAG_XSAVE_STD_SIZE);
    let l0d_1 = find_leaf(&sanitized, 0x0000_000d, 1).unwrap();
    assert_eq!(l0d_1.eax & L0D_1_EAX_XFD, 0);
    assert_eq!((l0d_1.ecx, l0d_1.edx), (0, 0));
    assert_eq!(l0d_1.ebx, TAG_XSAVE_COMPACT_SIZE);
    for stripped_subleaf in [3u32, 4, 17, 18] {
        assert!(find_leaf(&sanitized, 0x0000_000d, stripped_subleaf).is_none());
    }

    // Leaf 0x4000_0001 strips async-PF / poll-control / migration-control / msi-ext-dest-id.
    let kvm_pv = find_leaf(&sanitized, 0x4000_0001, 0).unwrap();
    assert_eq!(kvm_pv.eax, KVM_PV_TAG_FEATURES);

    // Leaf 0x8000_0001 strips SVM and AMD PMU bits; 0x8000_0008 clamps virtual address width to 48.
    let ext1 = find_leaf(&sanitized, 0x8000_0001, 0).unwrap();
    assert_eq!(ext1.ecx & EXT1_ECX_STRIP, 0);
    let ext8 = find_leaf(&sanitized, 0x8000_0008, 0).unwrap();
    assert_eq!((ext8.eax & 0xff) as u8, 52);
    assert_eq!(((ext8.eax >> 8) & 0xff) as u8, 48);
}

#[test]
fn duplicate_cpuid_entries_deduplicate_identical_and_reject_conflicting() {
    let mut identical = synthetic_host_cpuid(CpuGenTag::IntelIceLake, 46);
    identical.push(identical[0]);
    assert!(build_vcpu_cpuid(&identical, Some(CpuGenTag::IntelIceLake), 0, 1, 0).is_ok());
    assert!(build_vcpu_cpuid(&identical, None, 0, 1, 0).is_ok());

    let mut conflicting = synthetic_host_cpuid(CpuGenTag::IntelIceLake, 46);
    let mut bad = conflicting[1];
    bad.ecx ^= 1;
    conflicting.push(bad);
    assert_eq!(
        build_vcpu_cpuid(&conflicting, Some(CpuGenTag::IntelIceLake), 0, 1, 0).err(),
        Some(PlatformError::InvalidArgument)
    );
    assert_eq!(
        build_vcpu_cpuid(&conflicting, None, 0, 1, 0).err(),
        Some(PlatformError::InvalidArgument)
    );
}
