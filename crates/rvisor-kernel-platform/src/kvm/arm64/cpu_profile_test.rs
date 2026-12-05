use super::*;

/// Synthetic ID register snapshot modeling a baseline ARMv8.2-A server core
/// (e.g., Neoverse N1 / Graviton2 / Ampere Altra).
fn synthetic_v82_host() -> Arm64IdRegSnapshot {
    Arm64IdRegSnapshot {
        // EL0=1, EL1=1, FP=1 (FP16), AdvSIMD=1 (FP16), GIC=1, CSV2=2
        pfr0: nib(0, 1) | nib(1, 1) | nib(4, 1) | nib(5, 1) | nib(6, 1) | nib(14, 2),
        pfr1: 0,
        // AES=2, SHA1=1, SHA2=1, CRC32=1, Atomic=2, RDM=1, DP=1
        isar0: nib(1, 2) | nib(2, 1) | nib(3, 1) | nib(4, 1) | nib(5, 2) | nib(7, 1) | nib(11, 1),
        // DPB=1, LRCPC=1
        isar1: nib(0, 1) | nib(5, 1),
        isar2: None,
        // PARange=5 (48-bit), TGran4=0 (4 KiB supported), TGran64=0, TGran16=0
        mmfr0: nib(0, 5) | nib(6, 0) | nib(7, 0),
        // HAFDBS=2, HPDS=1, PAN=2
        mmfr1: nib(0, 2) | nib(3, 1) | nib(5, 2),
        mmfr2: 0,
    }
}

/// Synthetic ID register snapshot modeling an ARMv9.0-A Neoverse V2 server core
/// (e.g., AWS Graviton4 / NVIDIA Grace), including newer optional extensions
/// that MUST be clamped down when running under `arm64-v8.2` or `arm64-neoverse-v2`.
fn synthetic_neoverse_v2_host() -> Arm64IdRegSnapshot {
    Arm64IdRegSnapshot {
        // EL0=1, EL1=1, FP=1, AdvSIMD=1, GIC=1, DIT=1, CSV2=2, CSV3=1
        pfr0: nib(0, 1)
            | nib(1, 1)
            | nib(4, 1)
            | nib(5, 1)
            | nib(6, 1)
            | nib(12, 1)
            | nib(14, 2)
            | nib(15, 1),
        // BT=1, SSBS=2, MTE=2
        pfr1: nib(0, 1) | nib(1, 2) | nib(2, 2),
        // AES=2, SHA1=1, SHA2=2, CRC32=1, Atomic=2, RDM=1, SHA3=1, DP=1, FHM=1, TS=2, TLB=2, RNDR=1
        isar0: nib(1, 2)
            | nib(2, 1)
            | nib(3, 2)
            | nib(4, 1)
            | nib(5, 2)
            | nib(7, 1)
            | nib(8, 1)
            | nib(11, 1)
            | nib(12, 1)
            | nib(13, 2)
            | nib(14, 2)
            | nib(15, 1),
        // DPB=2, JSCVT=1, FCMA=1, LRCPC=2, FRINTTS=1, SB=1, SPECRES=1, BF16=1, DGH=1, I8MM=1
        isar1: nib(0, 2)
            | nib(3, 1)
            | nib(4, 1)
            | nib(5, 2)
            | nib(8, 1)
            | nib(9, 1)
            | nib(10, 1)
            | nib(11, 1)
            | nib(12, 1)
            | nib(13, 1),
        // WFxT=2, RPRES=1, CLRBHB=1 (future/extra fields clamped to 0)
        isar2: Some(nib(0, 2) | nib(1, 1) | nib(7, 1)),
        // PARange=5 (48-bit), TGran4=0, TGran64=0, TGran16=1
        mmfr0: nib(0, 5) | nib(5, 1) | nib(6, 0) | nib(7, 0),
        // HAFDBS=2, HPDS=1, PAN=3, AFP=1
        mmfr1: nib(0, 2) | nib(3, 1) | nib(5, 3) | nib(11, 1),
        // ST=1, AT=1, BBM=2
        mmfr2: nib(7, 1) | nib(8, 1) | nib(13, 2),
    }
}

#[test]
fn tag_parse_format_and_u8_roundtrip() {
    for &tag in Arm64CpuTag::ALL {
        assert_eq!(Arm64CpuTag::parse(tag.as_str()), Some(tag));
        assert_eq!(Arm64CpuTag::from_u8(tag.to_u8()), Some(tag));
    }
    assert_eq!(Arm64CpuTag::Arm64V82.as_str(), "arm64-v8.2");
    assert_eq!(Arm64CpuTag::Arm64NeoverseV2.as_str(), "arm64-neoverse-v2");
    // Cross-arch / unknown tags must be rejected.
    for bad in [
        "",
        "intel-ice-lake",
        "amd-zen4",
        "arm64-v9",
        "ARM64-V8.2",
        "arm64-v8.2 ",
    ] {
        assert_eq!(Arm64CpuTag::parse(bad), None);
    }
    assert_eq!(Arm64CpuTag::from_u8(0), None);
    assert_eq!(Arm64CpuTag::from_u8(3), None);
    assert_eq!(Arm64CpuTag::from_u8(u8::MAX), None);
}

#[test]
fn v82_and_neoverse_v2_tag_detection_and_monotonicity() {
    let v82 = synthetic_v82_host();
    assert_eq!(
        supported_tags_for_snapshot(&v82, 48),
        vec![Arm64CpuTag::Arm64V82]
    );

    let v2 = synthetic_neoverse_v2_host();
    assert_eq!(
        supported_tags_for_snapshot(&v2, 48),
        vec![Arm64CpuTag::Arm64V82, Arm64CpuTag::Arm64NeoverseV2]
    );

    // Every Neoverse V2 masked view MUST also satisfy arm64-v8.2 (strict monotonicity).
    let masked_v2 = compute_masked_regs(Arm64CpuTag::Arm64NeoverseV2, &v2, 48).expect("mask v2");
    assert!(host_satisfies_tag(Arm64CpuTag::Arm64V82, &masked_v2, 48));
    assert!(host_satisfies_tag(
        Arm64CpuTag::Arm64NeoverseV2,
        &masked_v2,
        48
    ));
}

#[test]
fn masking_v82_produces_identical_governed_regs_across_v82_and_neoverse_v2() {
    let mut v82 = synthetic_v82_host();
    let mut v2 = synthetic_neoverse_v2_host();
    // Equalize non-governed KVM-fixed fields (CSV2/CSV3/TGran16/isar2 presence) to verify
    // every governed feature nibble clamps to the exact same allowlist across generations.
    v82.pfr0 |= nib(15, 1);
    v82.mmfr0 |= nib(5, 1);
    v82.isar2 = Some(0);
    v2.isar2 = Some(nib(0, 2) | nib(1, 1) | nib(7, 1) | nib(13, 1));

    let m_v82 = compute_masked_regs(Arm64CpuTag::Arm64V82, &v82, 40).expect("mask v82");
    let m_v2 = compute_masked_regs(Arm64CpuTag::Arm64V82, &v2, 48).expect("mask v2 as v82");
    assert_eq!(m_v82, m_v2);

    // Confirm FP and AdvSIMD stay equal (KVM invariant) and newer features are stripped.
    assert_eq!((m_v2.pfr0 >> 16) & 0xF, (m_v2.pfr0 >> 20) & 0xF);
    assert_eq!((m_v2.pfr0 >> 16) & 0xF, 0);
    assert_eq!((m_v2.pfr0 >> 48) & 0xF, 0); // DIT stripped
    assert_eq!(m_v2.pfr1, 0); // BTI/SSBS/MTE stripped
    assert_eq!((m_v2.isar0 >> 32) & 0xF, 0); // SHA3 stripped
    assert_eq!((m_v2.isar0 >> 60) & 0xF, 0); // RNDR stripped
    assert_eq!((m_v2.isar1 >> 44) & 0xF, 0); // BF16 stripped
    assert_eq!((m_v2.isar1 >> 52) & 0xF, 0); // I8MM stripped
    assert_eq!(m_v2.isar2, Some(0)); // ISAR2 extensions stripped
    assert_eq!((m_v2.mmfr1 >> 44) & 0xF, 0); // AFP stripped
    assert_eq!(m_v2.mmfr2, 0); // LSE2/TTST/BBM stripped
}

#[test]
fn signed_nibble_semantics_reject_absent_fp_advsimd_and_tgran4() {
    let base = synthetic_v82_host();

    // FP = 0xF (-1 = absent) MUST fail signed comparison against required FP >= 0.
    let mut no_fp = base;
    no_fp.pfr0 = (no_fp.pfr0 & !mask(4)) | nib(4, 0xF);
    assert!(!host_satisfies_tag(Arm64CpuTag::Arm64V82, &no_fp, 40));
    assert_eq!(
        compute_masked_regs(Arm64CpuTag::Arm64V82, &no_fp, 40),
        Err(PlatformError::Unsupported)
    );

    // AdvSIMD = 0xF (-1 = absent) MUST fail signed comparison.
    let mut no_simd = base;
    no_simd.pfr0 = (no_simd.pfr0 & !mask(5)) | nib(5, 0xF);
    assert!(!host_satisfies_tag(Arm64CpuTag::Arm64V82, &no_simd, 40));

    // TGran4 = 0xF (-1 = 4 KiB unsupported) MUST fail signed comparison.
    let mut no_4k = base;
    no_4k.mmfr0 = (no_4k.mmfr0 & !mask(7)) | nib(7, 0xF);
    assert!(!host_satisfies_tag(Arm64CpuTag::Arm64V82, &no_4k, 40));

    // TGran4 = 1 (4 KiB + LPA2) MUST pass signed comparison (>= 0).
    let mut lpa2_4k = base;
    lpa2_4k.mmfr0 = (lpa2_4k.mmfr0 & !mask(7)) | nib(7, 1);
    assert!(host_satisfies_tag(Arm64CpuTag::Arm64V82, &lpa2_4k, 40));
}

#[test]
fn host_ipa_bits_and_missing_features_reject_tags() {
    let v2 = synthetic_neoverse_v2_host();

    // Host IPA < 40 rejects both tags.
    assert!(supported_tags_for_snapshot(&v2, 36).is_empty());

    // Dropping BF16 (isar1 n11) drops arm64-neoverse-v2 while keeping arm64-v8.2.
    let mut no_bf16 = v2;
    no_bf16.isar1 &= !mask(11);
    assert_eq!(
        supported_tags_for_snapshot(&no_bf16, 48),
        vec![Arm64CpuTag::Arm64V82]
    );

    // Dropping LSE (isar0 n5 = 0) rejects both tags.
    let mut no_lse = v2;
    no_lse.isar0 &= !mask(5);
    assert!(supported_tags_for_snapshot(&no_lse, 48).is_empty());

    // Dropping PARange below 40-bit (mmfr0 n0 = 1 => 36-bit) rejects both tags.
    let mut small_pa = v2;
    small_pa.mmfr0 = (small_pa.mmfr0 & !mask(0)) | nib(0, 1);
    assert!(supported_tags_for_snapshot(&small_pa, 48).is_empty());
}
