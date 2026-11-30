#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

//! Cross-crate bit-lock tests pinning `rvisor_kernel_platform::x86_64_ami_cpu_caps_mask`
//! against `rvisor_infra_ami::cpu_caps::X86_*` and `MachineRegistry::builtin()`.
//!
//! `rvisor-kernel-platform` sits below `rvisor-infra-ami` in the workspace dependency graph
//! and mirrors the `X86_*` bit positions (`0..=7`). These tests run on both
//! `Linux (x86_64)` and `Linux (arm64)` in CI so any drift between the two crates fails
//! immediately.

use rvisor_infra_ami::{
    ARCH_X86_64, BinaryVersion, HelloVerifyError, HostHardwareFacts, MachineRegistry,
    VerifyTolerances, cpu_caps,
};
use rvisor_kernel_arch::x86_64::CpuFeatures as X86_64CpuFeatures;
use rvisor_kernel_platform::x86_64_ami_cpu_caps_mask;
use rvisor_worker::probe::ami_cpu_caps_from_x86_64_features;

#[test]
fn single_cpuid_bits_lock_to_infra_ami_constants() {
    assert_eq!(x86_64_ami_cpu_caps_mask(&X86_64CpuFeatures::default()), 0);
    assert_eq!(
        ami_cpu_caps_from_x86_64_features(&X86_64CpuFeatures::default()),
        0
    );

    let cases: [(&str, X86_64CpuFeatures, u64); 8] = [
        (
            "leaf1_ecx[20] SSE4.2 -> X86_SSE4_2",
            X86_64CpuFeatures {
                leaf1_ecx: 1 << 20,
                ..X86_64CpuFeatures::default()
            },
            cpu_caps::X86_SSE4_2,
        ),
        (
            "leaf1_ecx[25] AES-NI -> X86_AES_NI",
            X86_64CpuFeatures {
                leaf1_ecx: 1 << 25,
                ..X86_64CpuFeatures::default()
            },
            cpu_caps::X86_AES_NI,
        ),
        (
            "leaf1_ecx[1] PCLMULQDQ -> X86_PCLMULQDQ",
            X86_64CpuFeatures {
                leaf1_ecx: 1 << 1,
                ..X86_64CpuFeatures::default()
            },
            cpu_caps::X86_PCLMULQDQ,
        ),
        (
            "leaf7_ebx[5] AVX2 -> X86_AVX2",
            X86_64CpuFeatures {
                leaf7_ebx: 1 << 5,
                ..X86_64CpuFeatures::default()
            },
            cpu_caps::X86_AVX2,
        ),
        (
            "leaf7_ebx[16] AVX512F -> X86_AVX512F",
            X86_64CpuFeatures {
                leaf7_ebx: 1 << 16,
                ..X86_64CpuFeatures::default()
            },
            cpu_caps::X86_AVX512F,
        ),
        (
            "leaf7_ecx[11] AVX512_VNNI -> X86_AVX512_VNNI",
            X86_64CpuFeatures {
                leaf7_ecx: 1 << 11,
                ..X86_64CpuFeatures::default()
            },
            cpu_caps::X86_AVX512_VNNI,
        ),
        (
            "leaf7_1_eax[5] AVX512_BF16 -> X86_AVX512_BF16",
            X86_64CpuFeatures {
                leaf7_1_eax: 1 << 5,
                ..X86_64CpuFeatures::default()
            },
            cpu_caps::X86_AVX512_BF16,
        ),
        (
            "leaf7_edx[24] AMX_TILE -> X86_AMX_TILE",
            X86_64CpuFeatures {
                leaf7_edx: 1 << 24,
                ..X86_64CpuFeatures::default()
            },
            cpu_caps::X86_AMX_TILE,
        ),
    ];

    let mut union = 0u64;
    for (label, features, expected) in cases {
        let from_platform = x86_64_ami_cpu_caps_mask(&features);
        let from_worker = ami_cpu_caps_from_x86_64_features(&features);
        assert_eq!(from_platform, expected, "{label} (platform)");
        assert_eq!(from_worker, expected, "{label} (worker)");
        assert_eq!(expected.count_ones(), 1, "{label} must map to a single bit");
        assert_eq!(
            union & expected,
            0,
            "{label} collided with another X86_* bit"
        );
        union |= expected;
    }

    assert_eq!(union, cpu_caps::X86_AVX512_AI | cpu_caps::X86_AMX_TILE);
}

#[test]
fn all_cpuid_bits_set_emits_only_canonical_x86_64_caps() {
    let expected_union = cpu_caps::X86_SSE4_2
        | cpu_caps::X86_AES_NI
        | cpu_caps::X86_PCLMULQDQ
        | cpu_caps::X86_AVX2
        | cpu_caps::X86_AVX512F
        | cpu_caps::X86_AVX512_VNNI
        | cpu_caps::X86_AVX512_BF16
        | cpu_caps::X86_AMX_TILE;

    let all_set = X86_64CpuFeatures {
        vendor_id: [0xFF; 12],
        leaf1_ecx: u32::MAX,
        leaf1_edx: u32::MAX,
        leaf7_ebx: u32::MAX,
        leaf7_ecx: u32::MAX,
        leaf7_edx: u32::MAX,
        leaf7_1_eax: u32::MAX,
        ext_leaf1_ecx: u32::MAX,
        ext_leaf1_edx: u32::MAX,
        phys_addr_bits: u8::MAX,
        virt_addr_bits: u8::MAX,
        clflush_size: u8::MAX,
        _pad: u8::MAX,
        xcr0: u64::MAX,
        reserved: [u64::MAX; 2],
    };

    let mask = x86_64_ami_cpu_caps_mask(&all_set);
    assert_eq!(mask, expected_union);
    assert_eq!(ami_cpu_caps_from_x86_64_features(&all_set), expected_union);
    assert_eq!(mask.count_ones(), 8, "only the 8 X86_* bits may be set");
    assert_eq!(
        mask & !0xFF,
        0,
        "reserved and ARM64 capability bits (8..=63) must remain 0"
    );

    // Every bit outside the 8 canonical CPUID sources must produce 0.
    let used_leaf1_ecx = (1 << 1) | (1 << 20) | (1 << 25);
    let used_leaf7_ebx = (1 << 5) | (1 << 16);
    let used_leaf7_ecx = 1 << 11;
    let used_leaf7_edx = 1 << 24;
    let used_leaf7_1_eax = 1 << 5;
    let only_other = X86_64CpuFeatures {
        leaf1_ecx: !used_leaf1_ecx,
        leaf7_ebx: !used_leaf7_ebx,
        leaf7_ecx: !used_leaf7_ecx,
        leaf7_edx: !used_leaf7_edx,
        leaf7_1_eax: !used_leaf7_1_eax,
        ..all_set
    };
    assert_eq!(x86_64_ami_cpu_caps_mask(&only_other), 0);
}

#[test]
fn zen3_zen4_and_sapphire_rapids_synthetic_features_verify_against_builtin_registry() {
    let registry = MachineRegistry::builtin();
    let tolerances = VerifyTolerances::default();
    let version = BinaryVersion::new(1).expect("v1 is valid");

    // Zen 3 baseline (g6e.12xlarge).
    let zen3_features = X86_64CpuFeatures {
        vendor_id: *b"AuthenticAMD",
        leaf1_ecx: (1 << 1) | (1 << 20) | (1 << 25) | (1 << 27) | (1 << 28),
        leaf7_ebx: (1 << 0) | (1 << 5),
        ext_leaf1_edx: 1 << 27,
        xcr0: 0x7,
        ..X86_64CpuFeatures::default()
    };
    let zen3_mask = ami_cpu_caps_from_x86_64_features(&zen3_features);
    assert_eq!(zen3_mask, cpu_caps::X86_BASELINE);

    let zen3_facts = HostHardwareFacts {
        machine_type: "g6e.12xlarge".to_owned(),
        arch: ARCH_X86_64.to_owned(),
        observed_vcpus: 48,
        observed_ram_mib: 393_216,
        observed_disk_mib: 3_623_936,
        observed_cpu_caps_mask: zen3_mask,
        observed_numa_nodes: 1,
        observed_gpu_kind: Some("nvidia-l40s".to_owned()),
        observed_gpu_count: 4,
        binary_version: version,
    };
    let verified_zen3 = registry
        .verify_hello_facts(&zen3_facts, &tolerances)
        .expect("synthetic Zen 3 facts must verify against g6e.12xlarge");
    assert_eq!(verified_zen3.observed_cpu_caps_mask, zen3_mask);

    // Dropping AVX2 must fail verification with MissingCpuCaps for X86_AVX2.
    let zen3_no_avx2 = X86_64CpuFeatures {
        leaf7_ebx: zen3_features.leaf7_ebx & !(1 << 5),
        ..zen3_features
    };
    let zen3_no_avx2_mask = ami_cpu_caps_from_x86_64_features(&zen3_no_avx2);
    let err = registry
        .verify_hello_facts(
            &HostHardwareFacts {
                observed_cpu_caps_mask: zen3_no_avx2_mask,
                ..zen3_facts
            },
            &tolerances,
        )
        .expect_err("dropping AVX2 must fail g6e.12xlarge verification");
    assert_eq!(
        err,
        HelloVerifyError::MissingCpuCaps {
            required_mask: cpu_caps::X86_BASELINE,
            observed_mask: zen3_no_avx2_mask,
            missing_mask: cpu_caps::X86_AVX2,
        }
    );

    // Zen 4 adds AVX-512F + AVX-512 VNNI + AVX-512 BF16 (m7a.8xlarge).
    let zen4_features = X86_64CpuFeatures {
        leaf7_ebx: zen3_features.leaf7_ebx | (1 << 16),
        leaf7_ecx: 1 << 11,
        leaf7_1_eax: 1 << 5,
        xcr0: 0xE7,
        ..zen3_features
    };
    let zen4_mask = ami_cpu_caps_from_x86_64_features(&zen4_features);
    assert_eq!(zen4_mask, cpu_caps::X86_AVX512_AI);

    let zen4_facts = HostHardwareFacts {
        machine_type: "m7a.8xlarge".to_owned(),
        arch: ARCH_X86_64.to_owned(),
        observed_vcpus: 32,
        observed_ram_mib: 131_072,
        observed_disk_mib: 204_800,
        observed_cpu_caps_mask: zen4_mask,
        observed_numa_nodes: 1,
        observed_gpu_kind: None,
        observed_gpu_count: 0,
        binary_version: version,
    };
    let verified_zen4 = registry
        .verify_hello_facts(&zen4_facts, &tolerances)
        .expect("synthetic Zen 4 facts must verify against m7a.8xlarge");
    assert_eq!(verified_zen4.observed_cpu_caps_mask, zen4_mask);

    // Dropping AVX-512 BF16 must fail m7a.8xlarge verification.
    let zen4_no_bf16 = X86_64CpuFeatures {
        leaf7_1_eax: 0,
        ..zen4_features
    };
    let zen4_no_bf16_mask = ami_cpu_caps_from_x86_64_features(&zen4_no_bf16);
    let err = registry
        .verify_hello_facts(
            &HostHardwareFacts {
                observed_cpu_caps_mask: zen4_no_bf16_mask,
                ..zen4_facts
            },
            &tolerances,
        )
        .expect_err("dropping AVX-512 BF16 must fail m7a.8xlarge verification");
    assert_eq!(
        err,
        HelloVerifyError::MissingCpuCaps {
            required_mask: cpu_caps::X86_AVX512_AI,
            observed_mask: zen4_no_bf16_mask,
            missing_mask: cpu_caps::X86_AVX512_BF16,
        }
    );

    // Sapphire Rapids adds AMX_TILE (c7i.8xlarge).
    let sr_features = X86_64CpuFeatures {
        vendor_id: *b"GenuineIntel",
        leaf7_edx: 1 << 24,
        ..zen4_features
    };
    let sr_mask = ami_cpu_caps_from_x86_64_features(&sr_features);
    assert_eq!(sr_mask, cpu_caps::X86_AVX512_AI | cpu_caps::X86_AMX_TILE);

    let sr_facts = HostHardwareFacts {
        machine_type: "c7i.8xlarge".to_owned(),
        arch: ARCH_X86_64.to_owned(),
        observed_vcpus: 32,
        observed_ram_mib: 65_536,
        observed_disk_mib: 204_800,
        observed_cpu_caps_mask: sr_mask,
        observed_numa_nodes: 1,
        observed_gpu_kind: None,
        observed_gpu_count: 0,
        binary_version: version,
    };
    let verified_sr = registry
        .verify_hello_facts(&sr_facts, &tolerances)
        .expect("synthetic Sapphire Rapids facts must verify against c7i.8xlarge");
    assert_eq!(verified_sr.observed_cpu_caps_mask, sr_mask);

    // Dropping AMX_TILE (leaving Zen 4 caps) must fail c7i.8xlarge verification.
    let err = registry
        .verify_hello_facts(
            &HostHardwareFacts {
                observed_cpu_caps_mask: zen4_mask,
                ..sr_facts
            },
            &tolerances,
        )
        .expect_err("dropping AMX_TILE must fail c7i.8xlarge verification");
    assert_eq!(
        err,
        HelloVerifyError::MissingCpuCaps {
            required_mask: cpu_caps::X86_AVX512_AI | cpu_caps::X86_AMX_TILE,
            observed_mask: zen4_mask,
            missing_mask: cpu_caps::X86_AMX_TILE,
        }
    );

    // Confirm guest_view() hides AMX_TILE, so AMI verification must use raw host features.
    let guest_view_mask = ami_cpu_caps_from_x86_64_features(&sr_features.guest_view());
    assert_eq!(guest_view_mask & cpu_caps::X86_AMX_TILE, 0);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn live_x86_64_host_info_and_ami_facts_agree() {
    use std::path::PathBuf;

    use rvisor_worker::probe::{
        ProbeOptions, fingerprint_x86_64_guest_view, probe_host, probe_host_ami_facts,
    };

    let info = rvisor_kernel_platform::x86_64_host_info();
    assert!(info.page_size_bytes > 0 && info.page_size_bytes.is_power_of_two());

    let version = BinaryVersion::new(1).expect("v1 is valid");
    let facts = probe_host_ami_facts("c7i.8xlarge", version)
        .expect("probe_host_ami_facts should succeed on Linux x86_64");
    assert_eq!(facts.observed_cpu_caps_mask, info.ami_cpu_caps_mask);

    let probe = probe_host(&ProbeOptions {
        reclaimable: false,
        reclaim_notice_ms: 0,
        warden_bin: PathBuf::from("/nonexistent/rvisor-warden"),
    });
    assert_eq!(probe.page_size_bytes, info.page_size_bytes);
    assert_eq!(
        probe.cpu_feature_fingerprint,
        fingerprint_x86_64_guest_view(&info.guest_view)
    );
}
