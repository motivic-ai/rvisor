use super::*;

#[test]
fn parse_proc_helpers() {
    assert_eq!(
        parse_meminfo_line_mib("MemTotal:       82356304 kB\n"),
        Some(80_426)
    );
    assert_eq!(parse_meminfo_line_mib("MemFree:        1000 kB\n"), None);
    assert_eq!(
        parse_kernel_version("6.6.87.2-microsoft-standard-WSL2\n"),
        (6, 6)
    );
    assert_eq!(parse_kernel_version("6.12-rc1"), (6, 12));
}

#[test]
fn sha256_matches_nist_abc_vector() {
    let digest = sha256(b"abc");
    let expected: [u8; 32] = [
        0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22,
        0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00,
        0x15, 0xad,
    ];
    assert_eq!(digest, expected);
}

#[test]
fn parse_auxv_and_maps_helpers() {
    let mut auxv = Vec::new();
    for (k, v) in [(3usize, 0x4000usize), (6usize, 4096usize), (0usize, 0usize)] {
        auxv.extend_from_slice(&k.to_ne_bytes());
        auxv.extend_from_slice(&v.to_ne_bytes());
    }
    assert_eq!(parse_auxv_pagesize(&auxv), Some(4096));

    let mut auxv_64k = Vec::new();
    for (k, v) in [(6usize, 65_536usize), (0usize, 0usize)] {
        auxv_64k.extend_from_slice(&k.to_ne_bytes());
        auxv_64k.extend_from_slice(&v.to_ne_bytes());
    }
    assert_eq!(parse_auxv_pagesize(&auxv_64k), Some(65_536));
    assert_eq!(parse_auxv_pagesize(&[]), None);

    assert_eq!(
        parse_maps_stack_va_bits(
            "7ffe6ac90000-7ffe6acb1000 rw-p 00000000 00:00 0          [stack]\n"
        ),
        Some(47)
    );
    assert_eq!(
        parse_maps_stack_va_bits(
            "ffffe1000000-ffffe1021000 rw-p 00000000 00:00 0          [stack]\n"
        ),
        Some(48)
    );
    assert_eq!(
        parse_maps_stack_va_bits(
            "007fe1000000-007fe1021000 rw-p 00000000 00:00 0          [stack]\n"
        ),
        Some(39)
    );
    assert_eq!(parse_maps_stack_va_bits("00400000-00401000 r-xp 0\n"), None);
}

#[test]
fn host_probe_returns_nonzero_resources() {
    let probe = probe_host(&ProbeOptions {
        reclaimable: true,
        reclaim_notice_ms: 120_000,
        warden_bin: PathBuf::from("/nonexistent/rvisor-warden"),
    });
    assert!(probe.total_cpu_millis >= 1000);
    assert!(probe.total_memory_mib > 0);
    assert!(probe.page_size_bytes.is_power_of_two() && probe.page_size_bytes >= 4096);
    assert!((39..=57).contains(&probe.user_va_bits));
    assert!(probe.reclaimable);
    assert_eq!(probe.reclaim_notice_ms, 120_000);
    assert_ne!(probe.cpu_feature_fingerprint, [0u8; 32]);
    assert_ne!(probe.warden_build_digest, [0u8; 32]);
}

use rvisor_kernel_arch::arm64::{hwcap, hwcap2};
use rvisor_kernel_arch::x86_64::cpuid_guest;

/// A Neoverse-N1-like host as `host_cpu_features()` would describe it (ID registers read
/// through `HWCAP_CPUID`), with `DCZID_EL0` = 64-byte blocks and a typical `CTR_EL0`.
fn n1_like_host() -> Arm64CpuFeatures {
    Arm64CpuFeatures {
        hwcap: hwcap::FP
            | hwcap::ASIMD
            | hwcap::EVTSTRM
            | hwcap::AES
            | hwcap::PMULL
            | hwcap::SHA1
            | hwcap::SHA2
            | hwcap::CRC32
            | hwcap::ATOMICS
            | hwcap::FPHP
            | hwcap::ASIMDHP
            | hwcap::CPUID
            | hwcap::ASIMDRDM
            | hwcap::LRCPC
            | hwcap::DCPOP
            | hwcap::ASIMDDP
            | hwcap::SSBS,
        hwcap2: 0,
        id_aa64isar0: 0x0000_1000_1021_1120,
        id_aa64isar1: 0x0000_0000_0010_0001,
        id_aa64pfr0: 0x1100_0000_1011_1111,
        id_aa64pfr1: 0x0000_0000_0000_0010,
        id_aa64mmfr0: 0x0000_0000_0010_1125,
        id_aa64mmfr1: 0x0000_0000_1012_1122,
        dczid_el0: 0x4,
        ctr_el0: 0x8444_c004,
    }
}

#[test]
fn arm64_fingerprint_ignores_features_hidden_from_guests() {
    let base = n1_like_host();
    let want = fingerprint_arm64_guest_view(&base);
    let hidden_hwcap = [
        hwcap::SVE,
        hwcap::PACA,
        hwcap::PACG,
        hwcap::CPUID,
        hwcap::SSBS,
        hwcap::SB,
    ];
    let hidden_hwcap2 = [
        hwcap2::SVE2,
        hwcap2::RNG,
        hwcap2::BTI,
        hwcap2::MTE,
        hwcap2::SME,
        hwcap2::MOPS,
    ];
    for bit in hidden_hwcap {
        let host = Arm64CpuFeatures {
            hwcap: base.hwcap ^ bit,
            ..base
        };
        assert_eq!(fingerprint_arm64_guest_view(&host), want, "hwcap {bit:#x}");
    }
    for bit in hidden_hwcap2 {
        let host = Arm64CpuFeatures {
            hwcap2: base.hwcap2 ^ bit,
            ..base
        };
        assert_eq!(fingerprint_arm64_guest_view(&host), want, "hwcap2 {bit:#x}");
    }
    // Every hidden feature at once (a Neoverse-V1-like host with SVE, PAC, BTI, RNG), and ID
    // registers that differ (a guest is never told it may read them).
    let v1_like = Arm64CpuFeatures {
        hwcap: base.hwcap | !hwcap::GUEST,
        hwcap2: base.hwcap2 | !hwcap2::GUEST,
        id_aa64isar0: 0x0221_1000_1021_1120,
        id_aa64isar1: 0x0000_0011_0021_1111,
        id_aa64pfr0: 0x1101_0001_1011_1111,
        id_aa64pfr1: 0x0000_0000_0000_0021,
        id_aa64mmfr0: 0x0000_0000_0010_1125,
        id_aa64mmfr1: 0x0000_0000_1031_2122,
        ..base
    };
    assert_eq!(fingerprint_arm64_guest_view(&v1_like), want);
    // Host features and the guest view of them fingerprint the same.
    assert_eq!(fingerprint_arm64_guest_view(&base.guest_view()), want);
}

#[test]
fn arm64_fingerprint_tracks_everything_a_guest_is_shown() {
    let base = n1_like_host();
    let variants = [
        base,
        // `dc zva` block size 128 bytes instead of 64 (glibc caches it for `memset`).
        Arm64CpuFeatures {
            dczid_el0: 0x5,
            ..base
        },
        // `dc zva` prohibited.
        Arm64CpuFeatures {
            dczid_el0: 0x14,
            ..base
        },
        // Different cache-line sizes (libgcc caches them).
        Arm64CpuFeatures {
            ctr_el0: 0x8444_8004,
            ..base
        },
        // A shown hwcap bit missing (LSE atomics).
        Arm64CpuFeatures {
            hwcap: base.hwcap & !hwcap::ATOMICS,
            ..base
        },
        // A shown hwcap bit added (SHA-512).
        Arm64CpuFeatures {
            hwcap: base.hwcap | hwcap::SHA512,
            ..base
        },
        // A shown hwcap2 bit added (BF16).
        Arm64CpuFeatures {
            hwcap2: base.hwcap2 | hwcap2::BF16,
            ..base
        },
    ];
    let digests: Vec<Digest> = variants.iter().map(fingerprint_arm64_guest_view).collect();
    for i in 0..digests.len() {
        for j in i + 1..digests.len() {
            assert_ne!(digests[i], digests[j], "variants {i} and {j} collide");
        }
    }
}

/// Pins the byte encoding (tag, little-endian fields in declaration order): the digest is
/// the same on every host, whatever its endianness. Expected value computed independently
/// (Python `hashlib.sha256`).
#[test]
fn arm64_fingerprint_encoding_is_pinned() {
    let digest = fingerprint_arm64_guest_view(&n1_like_host());
    assert_eq!(digest, ARM64_N1_LIKE_DIGEST);
}

const ARM64_N1_LIKE_DIGEST: Digest = [
    0x00, 0xf7, 0xec, 0xbb, 0xf4, 0x89, 0x5e, 0xbc, 0x1e, 0x9b, 0xf7, 0x0a, 0x62, 0x8e, 0x63, 0xa1,
    0x6f, 0x3b, 0x91, 0x7f, 0xbd, 0xf8, 0x51, 0xcd, 0xf9, 0x06, 0x9e, 0x84, 0x31, 0x62, 0xa2, 0x15,
];

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn arm64_probe_reports_the_guest_view_fingerprint() {
    let info = rvisor_kernel_platform::arm64_host_info();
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

/// A Skylake-like x86-64 host as `host_cpu_features()` would describe it, with AVX2 +
/// XSAVE/OSXSAVE + 64-byte `CLFLUSH` line + 46-bit physical / 48-bit virtual addresses and
/// typical host-only privileged/hypervisor bits set.
fn skylake_like_host() -> X86_64CpuFeatures {
    X86_64CpuFeatures {
        vendor_id: *b"GenuineIntel",
        leaf1_ecx: cpuid_guest::LEAF1_ECX | (1 << 5) | (1 << 21) | (1 << 31),
        leaf1_edx: cpuid_guest::LEAF1_EDX | (1 << 9) | (1 << 12) | (1 << 16),
        leaf7_ebx: (1 << 0)
            | (1 << 3)
            | (1 << 5)
            | (1 << 8)
            | (1 << 9)
            | (1 << 18)
            | (1 << 19)
            | (1 << 23)
            | (1 << 7)
            | (1 << 10)
            | (1 << 20),
        leaf7_ecx: (1 << 2) | (1 << 3) | (1 << 4),
        leaf7_edx: (1 << 10) | (1 << 26),
        leaf7_1_eax: 1 << 21,
        ext_leaf1_ecx: (1 << 0) | (1 << 5) | (1 << 8) | (1 << 2),
        ext_leaf1_edx: cpuid_guest::EXT_LEAF1_EDX | (1 << 26),
        phys_addr_bits: 46,
        virt_addr_bits: 48,
        clflush_size: 8,
        _pad: 0,
        xcr0: 0x7 | (1 << 9),
        reserved: [0; 2],
    }
}

#[test]
fn x86_64_fingerprint_ignores_features_hidden_from_guests() {
    let base = skylake_like_host();
    let want = fingerprint_x86_64_guest_view(&base);
    assert_ne!(want, [0u8; 32]);
    assert_eq!(fingerprint_x86_64_guest_view(&base), want);

    // Individual hidden bits across every leaf and XCR0.
    for bit in [1u32 << 5, 1 << 6, 1 << 21, 1 << 31] {
        let host = X86_64CpuFeatures {
            leaf1_ecx: base.leaf1_ecx ^ bit,
            ..base
        };
        assert_eq!(
            fingerprint_x86_64_guest_view(&host),
            want,
            "leaf1_ecx {bit:#x}"
        );
    }
    for bit in [1u32 << 9, 1 << 12, 1 << 16] {
        let host = X86_64CpuFeatures {
            leaf1_edx: base.leaf1_edx ^ bit,
            ..base
        };
        assert_eq!(
            fingerprint_x86_64_guest_view(&host),
            want,
            "leaf1_edx {bit:#x}"
        );
    }
    for bit in [1u32 << 2, 1 << 7, 1 << 10, 1 << 20] {
        let host = X86_64CpuFeatures {
            leaf7_ebx: base.leaf7_ebx ^ bit,
            ..base
        };
        assert_eq!(
            fingerprint_x86_64_guest_view(&host),
            want,
            "leaf7_ebx {bit:#x}"
        );
    }
    for bit in [1u32 << 2, 1 << 3, 1 << 4, 1 << 16] {
        let host = X86_64CpuFeatures {
            leaf7_ecx: base.leaf7_ecx ^ bit,
            ..base
        };
        assert_eq!(
            fingerprint_x86_64_guest_view(&host),
            want,
            "leaf7_ecx {bit:#x}"
        );
    }
    for bit in [1u32 << 10, 1 << 24, 1 << 26] {
        let host = X86_64CpuFeatures {
            leaf7_edx: base.leaf7_edx ^ bit,
            ..base
        };
        assert_eq!(
            fingerprint_x86_64_guest_view(&host),
            want,
            "leaf7_edx {bit:#x}"
        );
    }
    for bit in [1u32 << 21, 1 << 31] {
        let host = X86_64CpuFeatures {
            leaf7_1_eax: base.leaf7_1_eax ^ bit,
            ..base
        };
        assert_eq!(
            fingerprint_x86_64_guest_view(&host),
            want,
            "leaf7_1_eax {bit:#x}"
        );
    }
    for bit in [1u32 << 2, 1 << 12] {
        let host = X86_64CpuFeatures {
            ext_leaf1_ecx: base.ext_leaf1_ecx ^ bit,
            ..base
        };
        assert_eq!(
            fingerprint_x86_64_guest_view(&host),
            want,
            "ext_leaf1_ecx {bit:#x}"
        );
    }
    for bit in [1u32 << 26, 1 << 30] {
        let host = X86_64CpuFeatures {
            ext_leaf1_edx: base.ext_leaf1_edx ^ bit,
            ..base
        };
        assert_eq!(
            fingerprint_x86_64_guest_view(&host),
            want,
            "ext_leaf1_edx {bit:#x}"
        );
    }
    for bit in [1u64 << 9, 1 << 18] {
        let host = X86_64CpuFeatures {
            xcr0: base.xcr0 ^ bit,
            ..base
        };
        assert_eq!(fingerprint_x86_64_guest_view(&host), want, "xcr0 {bit:#x}");
    }

    // Every hidden bit at once, plus different vendor string, _pad, and reserved words.
    let amd_with_all_hidden = X86_64CpuFeatures {
        vendor_id: *b"AuthenticAMD",
        leaf1_ecx: base.leaf1_ecx | !cpuid_guest::LEAF1_ECX,
        leaf1_edx: base.leaf1_edx | !cpuid_guest::LEAF1_EDX,
        leaf7_ebx: base.leaf7_ebx | !cpuid_guest::LEAF7_EBX,
        leaf7_ecx: base.leaf7_ecx | !cpuid_guest::LEAF7_ECX,
        leaf7_edx: base.leaf7_edx | !cpuid_guest::LEAF7_EDX,
        leaf7_1_eax: base.leaf7_1_eax | !cpuid_guest::LEAF7_1_EAX,
        ext_leaf1_ecx: base.ext_leaf1_ecx | !cpuid_guest::EXT_LEAF1_ECX,
        ext_leaf1_edx: base.ext_leaf1_edx | !cpuid_guest::EXT_LEAF1_EDX,
        _pad: 0xff,
        xcr0: base.xcr0 | !cpuid_guest::XCR0,
        reserved: [0xdead_beef, 0xcafe_babe],
        ..base
    };
    assert_eq!(fingerprint_x86_64_guest_view(&amd_with_all_hidden), want);
    // Host features and the guest view of them fingerprint the same.
    assert_eq!(fingerprint_x86_64_guest_view(&base.guest_view()), want);
}

#[test]
fn x86_64_fingerprint_tracks_everything_a_guest_is_shown() {
    let base = skylake_like_host();
    let variants = [
        base,
        // SSE4.2 removed.
        X86_64CpuFeatures {
            leaf1_ecx: base.leaf1_ecx & !(1 << 20),
            ..base
        },
        // AVX removed (also clears AVX-dependent bits and XCR0.YMM).
        X86_64CpuFeatures {
            leaf1_ecx: base.leaf1_ecx & !cpuid_guest::LEAF1_ECX_AVX,
            ..base
        },
        // AVX2 removed.
        X86_64CpuFeatures {
            leaf7_ebx: base.leaf7_ebx & !(1 << 5),
            ..base
        },
        // OSXSAVE removed (clears XCR0 and AVX/AVX-512 bits).
        X86_64CpuFeatures {
            leaf1_ecx: base.leaf1_ecx & !cpuid_guest::LEAF1_ECX_OSXSAVE,
            ..base
        },
        // AVX-512F + AVX-512 XCR0 components added.
        X86_64CpuFeatures {
            leaf7_ebx: base.leaf7_ebx | (1 << 16),
            xcr0: base.xcr0 | (1 << 5) | (1 << 6) | (1 << 7),
            ..base
        },
        // VAES added in leaf 7 ECX.
        X86_64CpuFeatures {
            leaf7_ecx: base.leaf7_ecx | (1 << 9),
            ..base
        },
        // RDTSCP removed in extended leaf 1 EDX.
        X86_64CpuFeatures {
            ext_leaf1_edx: base.ext_leaf1_edx & !(1 << 27),
            ..base
        },
        // Different CLFLUSH line size (128 bytes instead of 64).
        X86_64CpuFeatures {
            clflush_size: 16,
            ..base
        },
        // Different physical address width.
        X86_64CpuFeatures {
            phys_addr_bits: 48,
            ..base
        },
        // Different virtual address width (5-level paging).
        X86_64CpuFeatures {
            virt_addr_bits: 57,
            ..base
        },
    ];
    let digests: Vec<Digest> = variants.iter().map(fingerprint_x86_64_guest_view).collect();
    for i in 0..digests.len() {
        assert_ne!(digests[i], [0u8; 32]);
        for j in i + 1..digests.len() {
            assert_ne!(digests[i], digests[j], "variants {i} and {j} collide");
        }
    }
}

/// Pins the byte encoding (tag, little-endian fields in declaration order): the digest is
/// the same on every host, whatever its endianness. Expected value computed independently
/// (Python `hashlib.sha256`).
#[test]
fn x86_64_fingerprint_encoding_is_pinned() {
    let digest = fingerprint_x86_64_guest_view(&skylake_like_host());
    assert_eq!(digest, X86_64_SKYLAKE_LIKE_DIGEST);
}

const X86_64_SKYLAKE_LIKE_DIGEST: Digest = [
    0xed, 0xf1, 0xdd, 0xf0, 0x31, 0xaf, 0xc8, 0x2c, 0x3d, 0x98, 0xbe, 0xa7, 0x1f, 0xe2, 0x3e, 0x70,
    0xc2, 0xfc, 0x96, 0xe5, 0xfc, 0xbb, 0x77, 0xf2, 0x64, 0x3d, 0xce, 0xa8, 0x78, 0x91, 0xd6, 0xc6,
];

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn x86_64_probe_reports_the_guest_view_fingerprint() {
    let info = rvisor_kernel_platform::x86_64_host_info();
    let probe = probe_host(&ProbeOptions {
        reclaimable: false,
        reclaim_notice_ms: 0,
        warden_bin: PathBuf::from("/nonexistent/rvisor-warden"),
    });
    assert_eq!(probe.page_size_bytes, info.page_size_bytes);
    assert_ne!(probe.cpu_feature_fingerprint, [0u8; 32]);
    assert_eq!(
        probe.cpu_feature_fingerprint,
        fingerprint_x86_64_guest_view(&info.guest_view)
    );
}

#[test]
fn probe_gpu_classes_returns_empty_for_non_gpu_root() {
    let missing =
        std::env::temp_dir().join(format!("rvisor-probe-nonexistent-{}", std::process::id()));
    assert!(probe_gpu_classes_from_root(&missing).is_empty());
    assert!(probe_gpu_classes_from_inventory(&HostGpuInventory::default()).is_empty());
}

#[test]
fn probe_gpu_classes_populates_whole_and_mig_slots_from_synthetic_sysfs() {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rvisor-probe-gpu-classes-{}-{seq}",
        std::process::id()
    ));
    let write = |rel: &str, body: &str| {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };

    write(
        "proc/devices",
        "Character devices:\n195 nvidia\n236 nvidia-uvm\n510 nvidia-caps\n\nBlock devices:\n",
    );
    write(
        "proc/driver/nvidia/version",
        "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  Release Build\n",
    );
    write(
        "proc/driver/nvidia/gpus/0000:01:00.0/information",
        "Model: \t\t NVIDIA H100 80GB HBM3\n\
         GPU UUID: \t GPU-11111111-2222-3333-4444-555555555555\n\
         Bus Location: \t 0000:01:00.0\n\
         Device Minor: \t 0\n\
         GPU Excluded: \t No\n",
    );
    write("sys/bus/pci/devices/0000:01:00.0/vendor", "0x10de\n");
    write("sys/bus/pci/devices/0000:01:00.0/device", "0x2330\n");

    write(
        "proc/driver/nvidia/gpus/0000:02:00.0/information",
        "Model: \t\t NVIDIA A100-SXM4-80GB\n\
         GPU UUID: \t GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\n\
         Bus Location: \t 0000:02:00.0\n\
         Device Minor: \t 1\n\
         GPU Excluded: \t No\n",
    );
    write("sys/bus/pci/devices/0000:02:00.0/vendor", "0x10de\n");
    write("sys/bus/pci/devices/0000:02:00.0/device", "0x20b2\n");
    write(
        "proc/driver/nvidia/capabilities/gpu1/mig/gi1/access",
        "DeviceFileMinor: 12\n",
    );
    write(
        "proc/driver/nvidia/capabilities/gpu1/mig/gi1/ci0/access",
        "DeviceFileMinor: 13\n",
    );
    write(
        "proc/driver/nvidia/capabilities/gpu1/mig/gi2/access",
        "DeviceFileMinor: 14\n",
    );
    write(
        "proc/driver/nvidia/capabilities/gpu1/mig/gi2/ci0/access",
        "DeviceFileMinor: 15\n",
    );

    let classes = probe_gpu_classes_from_root(&root);
    let _ = fs::remove_dir_all(&root);

    assert_eq!(
        classes.len(),
        2,
        "expected 1 whole GPU class + 1 MIG class: {classes:?}"
    );
    let mig = classes
        .iter()
        .find(|c| c.class.pci_device_id == 0x20b2)
        .expect("MIG A100 class");
    assert_eq!(mig.count, 2);
    assert!(!mig.class.mig_profile.is_empty());
    assert_eq!(mig.class.driver_version, "580.105.08");
    assert_eq!(mig.model, "NVIDIA A100-SXM4-80GB");

    let whole = classes
        .iter()
        .find(|c| c.class.pci_device_id == 0x2330)
        .expect("whole H100 class");
    assert_eq!(whole.count, 1);
    assert!(whole.class.mig_profile.is_empty());
    assert_eq!(whole.class.driver_version, "580.105.08");
    assert_eq!(whole.model, "NVIDIA H100 80GB HBM3");
}

#[test]
fn probe_gpu_topology_from_fake_sysfs_discovers_pcie_and_numa_nodes() {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rvisor-probe-gpu-topo-{}-{seq}",
        std::process::id()
    ));
    let write = |rel: &str, body: &str| {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };

    write(
        "proc/devices",
        "Character devices:\n195 nvidia\n236 nvidia-uvm\n\nBlock devices:\n",
    );
    write(
        "proc/driver/nvidia/version",
        "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  Release Build\n",
    );
    write(
        "proc/driver/nvidia/gpus/0000:01:00.0/information",
        "Model: \t\t NVIDIA H100 80GB HBM3\n\
         GPU UUID: \t GPU-11111111-2222-3333-4444-555555555555\n\
         Bus Location: \t 0000:01:00.0\n\
         Device Minor: \t 0\n\
         GPU Excluded: \t No\n",
    );
    write("sys/bus/pci/devices/0000:01:00.0/vendor", "0x10de\n");
    write("sys/bus/pci/devices/0000:01:00.0/device", "0x2330\n");
    write("sys/bus/pci/devices/0000:01:00.0/numa_node", "0\n");

    write(
        "proc/driver/nvidia/gpus/0000:81:00.0/information",
        "Model: \t\t NVIDIA H100 80GB HBM3\n\
         GPU UUID: \t GPU-22222222-3333-4444-5555-666666666666\n\
         Bus Location: \t 0000:81:00.0\n\
         Device Minor: \t 1\n\
         GPU Excluded: \t No\n",
    );
    write("sys/bus/pci/devices/0000:81:00.0/vendor", "0x10de\n");
    write("sys/bus/pci/devices/0000:81:00.0/device", "0x2330\n");
    write("sys/bus/pci/devices/0000:81:00.0/numa_node", "1\n");

    let summary = probe_gpu_topology_from_root(&root);
    let _ = fs::remove_dir_all(&root);

    assert_eq!(summary.interconnect_tier, GpuInterconnectTier::Pcie);
    assert_eq!(summary.numa_node_count, 2);
    assert_eq!(summary.nvlink_island_count, 0);
    assert_eq!(summary.fabric_domain_hash, 0);
    assert!(summary.validate().is_ok());
}

#[test]
fn summarize_host_gpu_topology_preserves_nvlink_fabric_domain_hash() {
    let host_summary = HostGpuTopologySummary {
        interconnect_tier: HostInterconnectTier::NvLinkFabric,
        numa_node_count: 2,
        nvlink_island_count: 1,
        max_nvlink_island_size: 8,
        min_nvlink_links_per_gpu: 18,
        fabric_cluster_uuid: Some([0xAB; 16]),
        fabric_clique_id: Some(7),
    };
    let wire = summarize_host_gpu_topology(&host_summary);
    assert_eq!(wire.interconnect_tier, GpuInterconnectTier::NvLinkFabric);
    assert!(wire.has_fabric_domain());
    assert_eq!(
        Some(wire.fabric_domain_hash),
        host_summary.fabric_domain_hash()
    );
    assert_eq!(wire.max_nvlink_island_size, 8);
    assert!(wire.validate().is_ok());
}
