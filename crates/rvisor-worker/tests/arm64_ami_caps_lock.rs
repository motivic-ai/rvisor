#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

//! Cross-crate bit-lock tests pinning `rvisor_kernel_platform::arm64_ami_cpu_caps_mask`
//! against `rvisor_infra_ami::cpu_caps::ARM64_*` and `MachineRegistry::builtin()`.
//!
//! `rvisor-kernel-platform` sits below `rvisor-infra-ami` in the workspace dependency graph
//! and mirrors the `ARM64_*` bit positions (`32..=38`). These tests run on both
//! `Linux (x86_64)` and `Linux (arm64)` in CI so any drift between the two crates fails
//! immediately.

use rvisor_infra_ami::{
    ARCH_AARCH64, BinaryVersion, HelloVerifyError, HostHardwareFacts, MachineRegistry,
    VerifyTolerances, cpu_caps,
};
use rvisor_kernel_arch::arm64::{CpuFeatures as Arm64CpuFeatures, hwcap, hwcap2};
use rvisor_kernel_platform::arm64_ami_cpu_caps_mask;
use rvisor_worker::probe::ami_cpu_caps_from_arm64_features;

fn features_with_hwcaps(hc: u64, hc2: u64) -> Arm64CpuFeatures {
    Arm64CpuFeatures {
        hwcap: hc,
        hwcap2: hc2,
        ..Arm64CpuFeatures::default()
    }
}

#[test]
fn single_hwcap_bits_lock_to_infra_ami_constants() {
    assert_eq!(arm64_ami_cpu_caps_mask(&Arm64CpuFeatures::default()), 0);
    assert_eq!(
        ami_cpu_caps_from_arm64_features(&Arm64CpuFeatures::default()),
        0
    );

    let cases: [(&str, u64, u64, u64); 7] = [
        ("ASIMD -> ARM64_NEON", hwcap::ASIMD, 0, cpu_caps::ARM64_NEON),
        (
            "AES -> ARM64_CRYPTO_AES",
            hwcap::AES,
            0,
            cpu_caps::ARM64_CRYPTO_AES,
        ),
        (
            "ATOMICS -> ARM64_LSE",
            hwcap::ATOMICS,
            0,
            cpu_caps::ARM64_LSE,
        ),
        (
            "ASIMDDP -> ARM64_DOTPROD",
            hwcap::ASIMDDP,
            0,
            cpu_caps::ARM64_DOTPROD,
        ),
        ("BF16 -> ARM64_BF16", 0, hwcap2::BF16, cpu_caps::ARM64_BF16),
        ("SVE -> ARM64_SVE", hwcap::SVE, 0, cpu_caps::ARM64_SVE),
        ("SVE2 -> ARM64_SVE2", 0, hwcap2::SVE2, cpu_caps::ARM64_SVE2),
    ];

    let mut union = 0u64;
    for (label, hc, hc2, expected) in cases {
        let f = features_with_hwcaps(hc, hc2);
        let from_platform = arm64_ami_cpu_caps_mask(&f);
        let from_worker = ami_cpu_caps_from_arm64_features(&f);
        assert_eq!(from_platform, expected, "{label} (platform)");
        assert_eq!(from_worker, expected, "{label} (worker)");
        assert_eq!(expected.count_ones(), 1, "{label} must map to a single bit");
        assert_eq!(
            union & expected,
            0,
            "{label} collided with another ARM64_* bit"
        );
        union |= expected;
    }

    assert_eq!(union, cpu_caps::ARM64_NEOVERSE_V2_SET);
}

#[test]
fn all_hwcap_bits_set_emits_only_canonical_arm64_caps() {
    let expected_union = cpu_caps::ARM64_NEON
        | cpu_caps::ARM64_CRYPTO_AES
        | cpu_caps::ARM64_LSE
        | cpu_caps::ARM64_DOTPROD
        | cpu_caps::ARM64_BF16
        | cpu_caps::ARM64_SVE
        | cpu_caps::ARM64_SVE2;

    let all_set = Arm64CpuFeatures {
        hwcap: u64::MAX,
        hwcap2: u64::MAX,
        id_aa64isar0: u64::MAX,
        id_aa64isar1: u64::MAX,
        id_aa64pfr0: u64::MAX,
        id_aa64pfr1: u64::MAX,
        id_aa64mmfr0: u64::MAX,
        id_aa64mmfr1: u64::MAX,
        dczid_el0: u32::MAX,
        ctr_el0: u32::MAX,
    };

    let mask = arm64_ami_cpu_caps_mask(&all_set);
    assert_eq!(mask, expected_union);
    assert_eq!(ami_cpu_caps_from_arm64_features(&all_set), expected_union);
    assert_eq!(mask.count_ones(), 7, "only the 7 ARM64_* bits may be set");
    assert_eq!(
        mask & 0xFFFF_FFFF,
        0,
        "x86-64 capability bits (0..=31) must remain 0"
    );

    // Every bit outside the 7 canonical hwcap/hwcap2 sources must produce 0.
    let used_hwcap = hwcap::ASIMD | hwcap::AES | hwcap::ATOMICS | hwcap::ASIMDDP | hwcap::SVE;
    let used_hwcap2 = hwcap2::BF16 | hwcap2::SVE2;
    let only_other = Arm64CpuFeatures {
        hwcap: !used_hwcap,
        hwcap2: !used_hwcap2,
        ..all_set
    };
    assert_eq!(arm64_ami_cpu_caps_mask(&only_other), 0);
}

#[test]
fn graviton3_and_graviton4_synthetic_features_verify_against_builtin_registry() {
    let registry = MachineRegistry::builtin();
    let tolerances = VerifyTolerances::default();
    let version = BinaryVersion::new(1).expect("v1 is valid");

    let graviton3_features = features_with_hwcaps(
        hwcap::FP
            | hwcap::ASIMD
            | hwcap::AES
            | hwcap::PMULL
            | hwcap::SHA1
            | hwcap::SHA2
            | hwcap::CRC32
            | hwcap::ATOMICS
            | hwcap::CPUID
            | hwcap::ASIMDDP
            | hwcap::SVE
            | hwcap::PACA
            | hwcap::PACG,
        hwcap2::DCPODP | hwcap2::I8MM | hwcap2::BF16 | hwcap2::RNG,
    );
    let g3_mask = ami_cpu_caps_from_arm64_features(&graviton3_features);
    assert_eq!(g3_mask, cpu_caps::ARM64_GRAVITON3_SET);

    let g3_facts = HostHardwareFacts {
        machine_type: "c7g.8xlarge".to_owned(),
        arch: ARCH_AARCH64.to_owned(),
        observed_vcpus: 32,
        observed_ram_mib: 65_536,
        observed_disk_mib: 204_800,
        observed_cpu_caps_mask: g3_mask,
        observed_numa_nodes: 1,
        observed_gpu_kind: None,
        observed_gpu_count: 0,
        binary_version: version,
    };
    let verified_g3 = registry
        .verify_hello_facts(&g3_facts, &tolerances)
        .expect("synthetic Graviton3 facts must verify against c7g.8xlarge");
    assert_eq!(verified_g3.observed_cpu_caps_mask, g3_mask);

    // Dropping SVE must fail verification with MissingCpuCaps for ARM64_SVE.
    let g3_no_sve = Arm64CpuFeatures {
        hwcap: graviton3_features.hwcap & !hwcap::SVE,
        ..graviton3_features
    };
    let g3_no_sve_mask = ami_cpu_caps_from_arm64_features(&g3_no_sve);
    let err = registry
        .verify_hello_facts(
            &HostHardwareFacts {
                observed_cpu_caps_mask: g3_no_sve_mask,
                ..g3_facts.clone()
            },
            &tolerances,
        )
        .expect_err("dropping SVE must fail c7g.8xlarge verification");
    assert_eq!(
        err,
        HelloVerifyError::MissingCpuCaps {
            required_mask: cpu_caps::ARM64_GRAVITON3_SET,
            observed_mask: g3_no_sve_mask,
            missing_mask: cpu_caps::ARM64_SVE,
        }
    );

    // Confirm guest_view() hides SVE, so AMI verification must use raw host features.
    let guest_view_mask = ami_cpu_caps_from_arm64_features(&graviton3_features.guest_view());
    assert_eq!(guest_view_mask & cpu_caps::ARM64_SVE, 0);

    // Graviton4 (Neoverse V2) adds SVE2.
    let graviton4_features = Arm64CpuFeatures {
        hwcap2: graviton3_features.hwcap2 | hwcap2::SVE2 | hwcap2::BTI | hwcap2::MTE,
        ..graviton3_features
    };
    let g4_mask = ami_cpu_caps_from_arm64_features(&graviton4_features);
    assert_eq!(g4_mask, cpu_caps::ARM64_NEOVERSE_V2_SET);

    let g4_facts = HostHardwareFacts {
        machine_type: "c8g.16xlarge".to_owned(),
        arch: ARCH_AARCH64.to_owned(),
        observed_vcpus: 64,
        observed_ram_mib: 131_072,
        observed_disk_mib: 409_600,
        observed_cpu_caps_mask: g4_mask,
        observed_numa_nodes: 1,
        observed_gpu_kind: None,
        observed_gpu_count: 0,
        binary_version: version,
    };
    let verified_g4 = registry
        .verify_hello_facts(&g4_facts, &tolerances)
        .expect("synthetic Graviton4 facts must verify against c8g.16xlarge");
    assert_eq!(verified_g4.observed_cpu_caps_mask, g4_mask);

    // Dropping SVE2 (leaving Graviton3 caps) must fail c8g.16xlarge verification.
    let err = registry
        .verify_hello_facts(
            &HostHardwareFacts {
                observed_cpu_caps_mask: g3_mask,
                ..g4_facts
            },
            &tolerances,
        )
        .expect_err("dropping SVE2 must fail c8g.16xlarge verification");
    assert_eq!(
        err,
        HelloVerifyError::MissingCpuCaps {
            required_mask: cpu_caps::ARM64_NEOVERSE_V2_SET,
            observed_mask: g3_mask,
            missing_mask: cpu_caps::ARM64_SVE2,
        }
    );
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn live_arm64_host_info_and_ami_facts_agree() {
    use std::path::PathBuf;

    use rvisor_worker::probe::{
        ProbeOptions, fingerprint_arm64_guest_view, probe_host, probe_host_ami_facts,
    };

    let info = rvisor_kernel_platform::arm64_host_info();
    assert!(info.page_size_bytes > 0 && info.page_size_bytes.is_power_of_two());

    let version = BinaryVersion::new(1).expect("v1 is valid");
    let facts = probe_host_ami_facts("c7g.8xlarge", version)
        .expect("probe_host_ami_facts should succeed on Linux arm64");
    assert_eq!(facts.observed_cpu_caps_mask, info.ami_cpu_caps_mask);

    let probe = probe_host(&ProbeOptions {
        reclaimable: false,
        reclaim_notice_ms: 0,
        warden_bin: PathBuf::from("/nonexistent/rvisor-warden"),
    });
    assert_eq!(probe.page_size_bytes, info.page_size_bytes);
    assert_eq!(
        probe.cpu_feature_fingerprint,
        fingerprint_arm64_guest_view(&info.guest_view)
    );
}
