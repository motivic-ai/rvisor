#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_live_probe_tests {
    use core::arch::x86_64::__cpuid;

    use super::super::x86_64::probe::{
        EXT_LEAF1_EDX_RDTSCP, EXT_LEAF7_EDX_INVARIANT_TSC, LEAF7_EBX_FSGSBASE,
    };
    use super::super::*;

    #[test]
    fn x86_64_host_cpu_features_probe_and_guest_view() {
        let host = host_cpu_features();
        assert_ne!(host.vendor_id, [0; 12], "vendor_id must be non-empty");
        assert_ne!(host.leaf1_edx & (1 << 26), 0, "SSE2 must be set on x86-64");
        assert!(
            host.clflush_size >= 8,
            "clflush_size ({}) must be >= 8 (64-byte line)",
            host.clflush_size
        );
        assert!(
            host.phys_addr_bits >= 36,
            "phys_addr_bits ({}) must be >= 36",
            host.phys_addr_bits
        );
        assert!(
            host.virt_addr_bits >= 48,
            "virt_addr_bits ({}) must be >= 48",
            host.virt_addr_bits
        );

        let view = host.guest_view();
        assert!(host.is_superset_of(&view));
        assert_eq!(view.guest_view(), view);
        assert_eq!(view.vendor_id, [0; 12]);
        assert_eq!(view._pad, 0);
        assert_eq!(view.reserved, [0; 2]);
    }

    #[test]
    fn x86_64_host_info_live_probe() {
        let info = x86_64_host_info();
        assert_eq!(info.features, host_cpu_features());
        assert_eq!(info.guest_view, info.features.guest_view());
        assert_eq!(info.page_size_bytes, 4096);
        assert!(
            info.clflush_line_bytes >= 64,
            "clflush_line_bytes ({}) must be >= 64",
            info.clflush_line_bytes
        );
        assert_eq!(
            info.clflush_line_bytes,
            decode_clflush_line_bytes(info.features.clflush_size)
        );
        assert!(
            info.phys_addr_bits >= 36,
            "phys_addr_bits ({}) must be >= 36",
            info.phys_addr_bits
        );
        assert!(
            info.virt_addr_bits >= 48,
            "virt_addr_bits ({}) must be >= 48",
            info.virt_addr_bits
        );
        assert_eq!(info.phys_addr_bits, info.features.phys_addr_bits);
        assert_eq!(info.virt_addr_bits, info.features.virt_addr_bits);
        assert_eq!(
            info.has_rdtscp,
            (info.features.ext_leaf1_edx & EXT_LEAF1_EDX_RDTSCP) != 0
        );
        assert_eq!(
            info.has_fsgsbase,
            (info.features.leaf7_ebx & LEAF7_EBX_FSGSBASE) != 0
        );
        assert_eq!(info.xcr0_mask, info.features.xcr0);
        assert_eq!(
            info.ami_cpu_caps_mask,
            x86_64_ami_cpu_caps_mask(&info.features)
        );
        let max_ext = __cpuid(0x8000_0000).eax;
        let want_invariant_tsc =
            max_ext >= 0x8000_0007 && (__cpuid(0x8000_0007).edx & EXT_LEAF7_EDX_INVARIANT_TSC) != 0;
        assert_eq!(info.has_invariant_tsc, want_invariant_tsc);
    }

    #[test]
    fn x86_64_host_microarch_level() {
        let raw = host_cpu_features();
        let raw_level = x86_64_microarch_level(&raw);
        let guest_level = x86_64_microarch_level(&raw.guest_view());
        eprintln!("x86_64 host microarch_level: raw=v{raw_level}, guest_view=v{guest_level}");
        assert!((1..=4).contains(&raw_level), "raw_level={raw_level}");
        assert!(
            (1..=raw_level).contains(&guest_level),
            "guest_level={guest_level} raw_level={raw_level}"
        );
    }
}

mod arm64_host_info_tests {
    use rvisor_kernel_arch::arm64::{CpuFeatures as Arm64CpuFeatures, hwcap, hwcap2};

    use super::super::ami_caps::*;
    use super::super::*;

    const GRAVITON3_SET: u64 =
        ARM64_NEON | ARM64_CRYPTO_AES | ARM64_LSE | ARM64_DOTPROD | ARM64_BF16 | ARM64_SVE;
    const NEOVERSE_V2_SET: u64 = GRAVITON3_SET | ARM64_SVE2;

    fn feats(hwcap: u64, hwcap2: u64) -> Arm64CpuFeatures {
        Arm64CpuFeatures {
            hwcap,
            hwcap2,
            ..Arm64CpuFeatures::default()
        }
    }

    #[test]
    fn ami_cap_bits_match_rvisor_infra_ami() {
        // Canonical values from `rvisor_infra_ami::cpu_caps`.
        assert_eq!(ARM64_NEON, 1 << 32);
        assert_eq!(ARM64_CRYPTO_AES, 1 << 33);
        assert_eq!(ARM64_LSE, 1 << 34);
        assert_eq!(ARM64_DOTPROD, 1 << 35);
        assert_eq!(ARM64_BF16, 1 << 36);
        assert_eq!(ARM64_SVE, 1 << 37);
        assert_eq!(ARM64_SVE2, 1 << 38);
        assert_eq!(NEOVERSE_V2_SET, 0x7F << 32);
    }

    #[test]
    fn ami_mask_is_zero_without_features() {
        assert_eq!(arm64_ami_cpu_caps_mask(&Arm64CpuFeatures::default()), 0);
    }

    #[test]
    fn ami_mask_maps_each_hwcap_bit() {
        let cases: [(u64, u64, u64); 7] = [
            (1 << 1, 0, ARM64_NEON),
            (1 << 3, 0, ARM64_CRYPTO_AES),
            (1 << 8, 0, ARM64_LSE),
            (1 << 20, 0, ARM64_DOTPROD),
            (0, 1 << 14, ARM64_BF16),
            (1 << 22, 0, ARM64_SVE),
            (0, 1 << 1, ARM64_SVE2),
        ];
        for (hw, hw2, want) in cases {
            assert_eq!(
                arm64_ami_cpu_caps_mask(&feats(hw, hw2)),
                want,
                "hwcap={hw:#x} hwcap2={hw2:#x}"
            );
        }
    }

    #[test]
    fn ami_mask_graviton3_and_neoverse_v2() {
        let g3_hwcap = hwcap::FP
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
            | hwcap::PACG;
        let g3_hwcap2 = hwcap2::DCPODP | hwcap2::I8MM | hwcap2::BF16 | hwcap2::RNG;
        assert_eq!(
            arm64_ami_cpu_caps_mask(&feats(g3_hwcap, g3_hwcap2)),
            GRAVITON3_SET
        );
        let v2_hwcap2 = g3_hwcap2 | hwcap2::SVE2 | hwcap2::BTI | hwcap2::MTE;
        assert_eq!(
            arm64_ami_cpu_caps_mask(&feats(g3_hwcap, v2_hwcap2)),
            NEOVERSE_V2_SET
        );
    }

    #[test]
    fn ami_mask_uses_raw_features_not_guest_view() {
        let host = feats(hwcap::ASIMD | hwcap::SVE, hwcap2::SVE2);
        assert_eq!(
            arm64_ami_cpu_caps_mask(&host),
            ARM64_NEON | ARM64_SVE | ARM64_SVE2
        );
        assert_eq!(arm64_ami_cpu_caps_mask(&host.guest_view()), ARM64_NEON);
    }

    #[test]
    fn ami_mask_ignores_unrelated_bits() {
        let used_hwcap = hwcap::ASIMD | hwcap::AES | hwcap::ATOMICS | hwcap::ASIMDDP | hwcap::SVE;
        let used_hwcap2 = hwcap2::BF16 | hwcap2::SVE2;
        let mut f = feats(!used_hwcap, !used_hwcap2);
        f.id_aa64isar0 = u64::MAX;
        f.id_aa64pfr0 = u64::MAX;
        f.dczid_el0 = u32::MAX;
        f.ctr_el0 = u32::MAX;
        assert_eq!(arm64_ami_cpu_caps_mask(&f), 0);
        assert_eq!(
            arm64_ami_cpu_caps_mask(&feats(u64::MAX, u64::MAX)),
            NEOVERSE_V2_SET
        );
    }

    #[test]
    fn dczid_decoding() {
        assert_eq!(decode_dczid_block_bytes(0x10 | 4), None, "DZP=1");
        assert_eq!(decode_dczid_block_bytes(0x10), None, "DZP=1, BS=0");
        assert_eq!(decode_dczid_block_bytes(4), Some(64));
        assert_eq!(decode_dczid_block_bytes(5), Some(128));
        assert_eq!(decode_dczid_block_bytes(0), Some(4));
        assert_eq!(decode_dczid_block_bytes(9), Some(2048));
        assert_eq!(decode_dczid_block_bytes(0xF), Some(4 << 15));
        // RES0 bits above DZP are ignored.
        assert_eq!(decode_dczid_block_bytes(0xFFFF_FFE4), Some(64));
    }

    #[test]
    fn ctr_line_decoding() {
        // DminLine=4, IminLine=4 (64 B lines), IDC/DIC set.
        let ctr64 = 0xB444_C004;
        assert_eq!(decode_ctr_dminline_bytes(ctr64), 64);
        assert_eq!(decode_ctr_iminline_bytes(ctr64), 64);
        // DminLine=5 (128 B), IminLine=4 (64 B).
        let ctr128 = 0x8445_C004;
        assert_eq!(decode_ctr_dminline_bytes(ctr128), 128);
        assert_eq!(decode_ctr_iminline_bytes(ctr128), 64);
        assert_eq!(decode_ctr_dminline_bytes(5 << 16), 128);
        assert_eq!(decode_ctr_iminline_bytes(5), 128);
        assert_eq!(decode_ctr_dminline_bytes(0), 4);
        assert_eq!(decode_ctr_iminline_bytes(0), 4);
        assert_eq!(decode_ctr_dminline_bytes(u32::MAX), 131_072);
        assert_eq!(decode_ctr_iminline_bytes(u32::MAX), 131_072);
    }
}

mod x86_64_host_info_tests {
    use rvisor_kernel_arch::x86_64::CpuFeatures as X86_64CpuFeatures;

    use super::super::ami_caps::*;
    use super::super::*;

    const X86_BASELINE: u64 = X86_SSE4_2 | X86_AES_NI | X86_PCLMULQDQ | X86_AVX2;
    const X86_AVX512_AI: u64 = X86_BASELINE | X86_AVX512F | X86_AVX512_VNNI | X86_AVX512_BF16;
    const X86_ALL: u64 = X86_AVX512_AI | X86_AMX_TILE;

    #[test]
    fn x86_ami_cap_bits_match_rvisor_infra_ami() {
        // Canonical values from `rvisor_infra_ami::cpu_caps`.
        assert_eq!(X86_SSE4_2, 1 << 0);
        assert_eq!(X86_AES_NI, 1 << 1);
        assert_eq!(X86_PCLMULQDQ, 1 << 2);
        assert_eq!(X86_AVX2, 1 << 3);
        assert_eq!(X86_AVX512F, 1 << 4);
        assert_eq!(X86_AVX512_VNNI, 1 << 5);
        assert_eq!(X86_AVX512_BF16, 1 << 6);
        assert_eq!(X86_AMX_TILE, 1 << 7);
        assert_eq!(X86_BASELINE, 0x0F);
        assert_eq!(X86_AVX512_AI, 0x7F);
        assert_eq!(X86_ALL, 0xFF);
    }

    #[test]
    fn x86_ami_mask_is_zero_without_features() {
        assert_eq!(x86_64_ami_cpu_caps_mask(&X86_64CpuFeatures::default()), 0);
    }

    #[test]
    fn x86_ami_mask_maps_each_cpuid_bit() {
        let cases: [(X86_64CpuFeatures, u64, &str); 8] = [
            (
                X86_64CpuFeatures {
                    leaf1_ecx: 1 << 20,
                    ..X86_64CpuFeatures::default()
                },
                X86_SSE4_2,
                "leaf1_ecx[20] SSE4.2",
            ),
            (
                X86_64CpuFeatures {
                    leaf1_ecx: 1 << 25,
                    ..X86_64CpuFeatures::default()
                },
                X86_AES_NI,
                "leaf1_ecx[25] AES-NI",
            ),
            (
                X86_64CpuFeatures {
                    leaf1_ecx: 1 << 1,
                    ..X86_64CpuFeatures::default()
                },
                X86_PCLMULQDQ,
                "leaf1_ecx[1] PCLMULQDQ",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_ebx: 1 << 5,
                    ..X86_64CpuFeatures::default()
                },
                X86_AVX2,
                "leaf7_ebx[5] AVX2",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_ebx: 1 << 16,
                    ..X86_64CpuFeatures::default()
                },
                X86_AVX512F,
                "leaf7_ebx[16] AVX512F",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_ecx: 1 << 11,
                    ..X86_64CpuFeatures::default()
                },
                X86_AVX512_VNNI,
                "leaf7_ecx[11] AVX512_VNNI",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_1_eax: 1 << 5,
                    ..X86_64CpuFeatures::default()
                },
                X86_AVX512_BF16,
                "leaf7_1_eax[5] AVX512_BF16",
            ),
            (
                X86_64CpuFeatures {
                    leaf7_edx: 1 << 24,
                    ..X86_64CpuFeatures::default()
                },
                X86_AMX_TILE,
                "leaf7_edx[24] AMX_TILE",
            ),
        ];
        for (features, want, label) in cases {
            assert_eq!(x86_64_ami_cpu_caps_mask(&features), want, "{label}");
        }
    }

    #[test]
    fn x86_ami_mask_zen3_zen4_sapphire_rapids() {
        let zen3 = X86_64CpuFeatures {
            vendor_id: *b"AuthenticAMD",
            leaf1_ecx: (1 << 1) | (1 << 20) | (1 << 25) | (1 << 27) | (1 << 28),
            leaf7_ebx: (1 << 0) | (1 << 5),
            ext_leaf1_edx: 1 << 27,
            xcr0: 0x7,
            ..X86_64CpuFeatures::default()
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&zen3), X86_BASELINE);

        let zen4 = X86_64CpuFeatures {
            leaf7_ebx: zen3.leaf7_ebx | (1 << 16),
            leaf7_ecx: 1 << 11,
            leaf7_1_eax: 1 << 5,
            xcr0: 0xE7,
            ..zen3
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&zen4), X86_AVX512_AI);

        let sapphire_rapids = X86_64CpuFeatures {
            vendor_id: *b"GenuineIntel",
            leaf7_edx: 1 << 24,
            ..zen4
        };
        assert_eq!(
            x86_64_ami_cpu_caps_mask(&sapphire_rapids),
            X86_AVX512_AI | X86_AMX_TILE
        );
    }

    #[test]
    fn x86_ami_mask_uses_raw_features_not_guest_view() {
        let host = X86_64CpuFeatures {
            leaf1_ecx: (1 << 1) | (1 << 20) | (1 << 25) | (1 << 27) | (1 << 28),
            leaf7_ebx: (1 << 5) | (1 << 16),
            leaf7_ecx: 1 << 11,
            leaf7_edx: 1 << 24, // AMX_TILE (hidden from guest_view)
            leaf7_1_eax: 1 << 5,
            // Linux omits XTILE_DATA from default XCR0; raw mask still reports AMX_TILE.
            xcr0: 0xE7,
            ..X86_64CpuFeatures::default()
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&host), X86_ALL);
        assert_eq!(x86_64_ami_cpu_caps_mask(&host.guest_view()), X86_AVX512_AI);
    }

    #[test]
    fn x86_ami_mask_ignores_unrelated_bits() {
        let used_leaf1_ecx = (1 << 1) | (1 << 20) | (1 << 25);
        let used_leaf7_ebx = (1 << 5) | (1 << 16);
        let used_leaf7_ecx = 1 << 11;
        let used_leaf7_edx = 1 << 24;
        let used_leaf7_1_eax = 1 << 5;
        let f = X86_64CpuFeatures {
            vendor_id: [0xFF; 12],
            leaf1_ecx: !used_leaf1_ecx,
            leaf1_edx: u32::MAX,
            leaf7_ebx: !used_leaf7_ebx,
            leaf7_ecx: !used_leaf7_ecx,
            leaf7_edx: !used_leaf7_edx,
            leaf7_1_eax: !used_leaf7_1_eax,
            ext_leaf1_ecx: u32::MAX,
            ext_leaf1_edx: u32::MAX,
            phys_addr_bits: u8::MAX,
            virt_addr_bits: u8::MAX,
            clflush_size: u8::MAX,
            _pad: u8::MAX,
            xcr0: u64::MAX,
            reserved: [u64::MAX; 2],
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&f), 0);

        let all_ones = X86_64CpuFeatures {
            leaf1_ecx: u32::MAX,
            leaf1_edx: u32::MAX,
            leaf7_ebx: u32::MAX,
            leaf7_ecx: u32::MAX,
            leaf7_edx: u32::MAX,
            leaf7_1_eax: u32::MAX,
            ext_leaf1_ecx: u32::MAX,
            ext_leaf1_edx: u32::MAX,
            xcr0: u64::MAX,
            ..X86_64CpuFeatures::default()
        };
        assert_eq!(x86_64_ami_cpu_caps_mask(&all_ones), X86_ALL);
    }

    #[test]
    fn clflush_line_bytes_decoding() {
        assert_eq!(decode_clflush_line_bytes(0), 0);
        assert_eq!(decode_clflush_line_bytes(1), 8);
        assert_eq!(decode_clflush_line_bytes(8), 64);
        assert_eq!(decode_clflush_line_bytes(16), 128);
        assert_eq!(decode_clflush_line_bytes(u8::MAX), 2040);
    }

    const V2_LEAF1_ECX_BITS: [u32; 6] = [0, 9, 13, 19, 20, 23];
    const V2_EXT_LEAF1_ECX_BITS: [u32; 1] = [0];

    const V3_LEAF1_ECX_BITS: [u32; 5] = [12, 22, 27, 28, 29];
    const V3_LEAF7_EBX_BITS: [u32; 3] = [3, 5, 8];
    const V3_EXT_LEAF1_ECX_BITS: [u32; 1] = [5];
    const V3_XCR0_BITS: [u32; 2] = [1, 2];

    const V4_LEAF7_EBX_BITS: [u32; 5] = [16, 17, 28, 30, 31];
    const V4_XCR0_BITS: [u32; 3] = [5, 6, 7];

    fn mask_u32(bits: &[u32]) -> u32 {
        let mut mask = 0;
        for &bit in bits {
            mask |= 1u32 << bit;
        }
        mask
    }

    fn mask_u64(bits: &[u32]) -> u64 {
        let mut mask = 0;
        for &bit in bits {
            mask |= 1u64 << bit;
        }
        mask
    }

    fn synthetic_v1() -> X86_64CpuFeatures {
        X86_64CpuFeatures::default()
    }

    fn synthetic_v2() -> X86_64CpuFeatures {
        X86_64CpuFeatures {
            leaf1_ecx: mask_u32(&V2_LEAF1_ECX_BITS),
            ext_leaf1_ecx: mask_u32(&V2_EXT_LEAF1_ECX_BITS),
            ..synthetic_v1()
        }
    }

    fn synthetic_v3() -> X86_64CpuFeatures {
        let mut f = synthetic_v2();
        f.leaf1_ecx |= mask_u32(&V3_LEAF1_ECX_BITS);
        f.leaf7_ebx |= mask_u32(&V3_LEAF7_EBX_BITS);
        f.ext_leaf1_ecx |= mask_u32(&V3_EXT_LEAF1_ECX_BITS);
        f.xcr0 |= mask_u64(&V3_XCR0_BITS);
        f
    }

    fn synthetic_v4() -> X86_64CpuFeatures {
        let mut f = synthetic_v3();
        f.leaf7_ebx |= mask_u32(&V4_LEAF7_EBX_BITS);
        f.xcr0 |= mask_u64(&V4_XCR0_BITS);
        f
    }

    #[test]
    fn x86_64_microarch_level_synthetic_levels() {
        assert_eq!(x86_64_microarch_level(&synthetic_v1()), 1);
        assert_eq!(x86_64_microarch_level(&synthetic_v2()), 2);
        assert_eq!(x86_64_microarch_level(&synthetic_v3()), 3);
        assert_eq!(x86_64_microarch_level(&synthetic_v4()), 4);
    }

    #[test]
    fn x86_64_microarch_level_drops_on_any_missing_bit() {
        let v2 = synthetic_v2();
        for bit in V2_LEAF1_ECX_BITS {
            let mut f = v2;
            f.leaf1_ecx &= !(1u32 << bit);
            assert_eq!(x86_64_microarch_level(&f), 1, "v2 missing leaf1_ecx[{bit}]");
        }
        for bit in V2_EXT_LEAF1_ECX_BITS {
            let mut f = v2;
            f.ext_leaf1_ecx &= !(1u32 << bit);
            assert_eq!(
                x86_64_microarch_level(&f),
                1,
                "v2 missing ext_leaf1_ecx[{bit}]"
            );
        }

        let v3 = synthetic_v3();
        for bit in V3_LEAF1_ECX_BITS {
            let mut f = v3;
            f.leaf1_ecx &= !(1u32 << bit);
            assert_eq!(x86_64_microarch_level(&f), 2, "v3 missing leaf1_ecx[{bit}]");
        }
        for bit in V3_LEAF7_EBX_BITS {
            let mut f = v3;
            f.leaf7_ebx &= !(1u32 << bit);
            assert_eq!(x86_64_microarch_level(&f), 2, "v3 missing leaf7_ebx[{bit}]");
        }
        for bit in V3_EXT_LEAF1_ECX_BITS {
            let mut f = v3;
            f.ext_leaf1_ecx &= !(1u32 << bit);
            assert_eq!(
                x86_64_microarch_level(&f),
                2,
                "v3 missing ext_leaf1_ecx[{bit}]"
            );
        }
        for bit in V3_XCR0_BITS {
            let mut f = v3;
            f.xcr0 &= !(1u64 << bit);
            assert_eq!(x86_64_microarch_level(&f), 2, "v3 missing xcr0[{bit}]");
        }

        let v4 = synthetic_v4();
        for bit in V4_LEAF7_EBX_BITS {
            let mut f = v4;
            f.leaf7_ebx &= !(1u32 << bit);
            assert_eq!(x86_64_microarch_level(&f), 3, "v4 missing leaf7_ebx[{bit}]");
        }
        for bit in V4_XCR0_BITS {
            let mut f = v4;
            f.xcr0 &= !(1u64 << bit);
            assert_eq!(x86_64_microarch_level(&f), 3, "v4 missing xcr0[{bit}]");
        }

        // Clearing a lower-level bit from a higher-level feature set drops below that lower level.
        for bit in V2_LEAF1_ECX_BITS {
            let mut f = v4;
            f.leaf1_ecx &= !(1u32 << bit);
            assert_eq!(
                x86_64_microarch_level(&f),
                1,
                "v4 missing v2 leaf1_ecx[{bit}]"
            );
        }
        for bit in V3_LEAF7_EBX_BITS {
            let mut f = v4;
            f.leaf7_ebx &= !(1u32 << bit);
            assert_eq!(
                x86_64_microarch_level(&f),
                2,
                "v4 missing v3 leaf7_ebx[{bit}]"
            );
        }
    }

    #[test]
    fn x86_64_microarch_level_preserved_by_guest_view() {
        for (features, want) in [
            (synthetic_v1(), 1),
            (synthetic_v2(), 2),
            (synthetic_v3(), 3),
            (synthetic_v4(), 4),
        ] {
            assert_eq!(
                x86_64_microarch_level(&features.guest_view()),
                want,
                "guest_view() changed microarch level for synthetic v{want}"
            );
        }
    }
}
