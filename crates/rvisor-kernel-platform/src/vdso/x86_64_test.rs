use super::linux_tsc::{resolve_tsc_freq_hz, tsc_hz_from_cpuid_leaf15};

use crate::vdso::{VvarData, VvarError, VvarUpdater, read_vvar_consistent};
use rvisor_kernel_core::Host;

#[test]
fn kvm_tsc_frequency_requires_an_advertised_kvm_timing_leaf() {
    use core::arch::x86_64::CpuidResult;
    let detect = |hypervisor, signature, max_leaf, khz| {
        super::linux_tsc::kvm_tsc_freq_hz(|leaf| {
            let mut value = CpuidResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            };
            match leaf {
                1 => value.ecx = if hypervisor { 1 << 31 } else { 0 },
                0x4000_0000 => {
                    assert!(hypervisor);
                    value.eax = max_leaf;
                    value.ebx = u32::from_le_bytes(signature);
                    value.ecx = u32::from_le_bytes(*b"VMKV");
                    value.edx = u32::from_le_bytes(*b"M\0\0\0");
                }
                0x4000_0010 => {
                    assert!(max_leaf >= leaf && signature == *b"KVMK");
                    value.eax = khz;
                }
                _ => panic!("unexpected CPUID leaf {leaf:x}"),
            }
            value
        })
    };
    assert_eq!(
        detect(true, *b"KVMK", 0x4000_0010, 2_700_000),
        Some(2_700_000_000)
    );
    assert_eq!(detect(true, *b"KVMK", 0x4000_0010, 0), None);
    assert_eq!(detect(true, *b"KVMK", 0x4000_0001, 2_700_000), None);
    assert_eq!(detect(true, *b"XenV", 0x4000_0010, 2_700_000), None);
    assert_eq!(detect(false, *b"KVMK", 0x4000_0010, 2_700_000), None);
}

#[test]
fn cpuid_leaf15_crystal_clock_hz_exact_and_edge_cases() {
    // Real Intel CPUID leaf 0x15 crystal-clock ratios (non-zero ecx):
    // Skylake / Ice Lake / Sapphire Rapids / Alder Lake examples
    assert_eq!(
        tsc_hz_from_cpuid_leaf15(2, 216, 24_000_000),
        Some(2_592_000_000)
    );
    assert_eq!(
        tsc_hz_from_cpuid_leaf15(2, 250, 24_000_000),
        Some(3_000_000_000)
    );
    assert_eq!(
        tsc_hz_from_cpuid_leaf15(2, 208, 25_000_000),
        Some(2_600_000_000)
    );
    assert_eq!(
        tsc_hz_from_cpuid_leaf15(1, 128, 38_400_000),
        Some(4_915_200_000)
    );
    assert_eq!(
        tsc_hz_from_cpuid_leaf15(7, 840, 25_000_000),
        Some(3_000_000_000)
    );

    // Zero denominator, numerator, or crystal clock -> None (forces bracket calibration).
    assert_eq!(tsc_hz_from_cpuid_leaf15(0, 216, 24_000_000), None);
    assert_eq!(tsc_hz_from_cpuid_leaf15(2, 0, 24_000_000), None);
    assert_eq!(tsc_hz_from_cpuid_leaf15(2, 216, 0), None);

    // Integer truncation to 0 -> None.
    assert_eq!(tsc_hz_from_cpuid_leaf15(2, 1, 1), None);

    // Maximum u32 * u32 product (`(2^32 - 1)^2 < u64::MAX`) computes cleanly via u128
    // without intermediate 32-bit overflow!
    assert_eq!(
        tsc_hz_from_cpuid_leaf15(1, u32::MAX, u32::MAX),
        Some((u32::MAX as u64) * (u32::MAX as u64))
    );
}

#[test]
fn resolve_tsc_freq_hz_injection_covers_leaf15_non_invariant_and_brackets() {
    // 1. !invariant_tsc short-circuits immediately without probing leaf 0x15 or brackets.
    assert_eq!(
        resolve_tsc_freq_hz(
            false,
            || panic!("must not query leaf 0x15 when !invariant_tsc"),
            || panic!("must not measure brackets when !invariant_tsc"),
        ),
        None
    );

    // 2. Non-zero CPUID leaf 0x15 returns exact crystal frequency without bracket sleep.
    let freq = resolve_tsc_freq_hz(
        true,
        || tsc_hz_from_cpuid_leaf15(2, 216, 24_000_000),
        || panic!("must not fall back to bracket calibration when leaf 0x15 succeeds"),
    );
    assert_eq!(freq, Some(2_592_000_000));

    // 3. Leaf 0x15 unavailable -> median of 3 bracket samples.
    let mut iter = [
        Some(4_310_000_000),
        Some(4_290_000_000),
        Some(4_300_000_000),
    ]
    .into_iter();
    let freq = resolve_tsc_freq_hz(true, || None, || iter.next().flatten());
    assert_eq!(freq, Some(4_300_000_000));

    // 4. Partial bracket failures (only 1 valid sample) still succeeds cleanly.
    let mut iter = [None, Some(3_500_000_000), None].into_iter();
    let freq = resolve_tsc_freq_hz(true, || None, || iter.next().flatten());
    assert_eq!(freq, Some(3_500_000_000));

    // 5. All brackets fail -> None.
    let freq = resolve_tsc_freq_hz(true, || None, || None);
    assert_eq!(freq, None);
}

#[test]
fn vvar_x86_64_non_invariant_tsc_fallback_preserves_cntvct_and_skips_rdtsc() {
    let host = crate::LinuxHost::new();
    let region = host.alloc_backing(4096).expect("alloc_backing");
    let base = region.base as *mut u8;
    {
        // SAFETY: `region` is a freshly mapped 4 KiB page-aligned RW backing.
        let mut updater = unsafe { VvarUpdater::from_raw(base) }.expect("VvarUpdater::from_raw");

        // Calibrate first so `cntvct_base` and `mono_base_ns` hold real non-zero values.
        let cal = updater
            .calibrate(
                1_000_000_000,
                1_700_000_000_000_000_000,
                0x1234_5678_9abc,
                3_000_000_000,
            )
            .expect("initial calibrate");
        assert_ne!(cal.mult, 0);
        assert_ne!(cal.shift, 0);
        assert_eq!(cal.cntvct_base, 0x1234_5678_9abc);

        // 1. Injected `!has_invariant_tsc()` on `freeze_for_snapshot_with_tsc`:
        //    MUST NOT invoke `rdtsc`, MUST clear `(mult, shift) = (0, 0)` (syscall fallback),
        //    and MUST NOT clobber `cntvct_base` with `0`!
        let frozen = updater.freeze_for_snapshot_with_tsc(false, || {
            panic!("freeze_for_snapshot_with_tsc must not read RDTSC when !invariant_tsc")
        });
        assert_eq!(frozen.mult, 0);
        assert_eq!(frozen.shift, 0);
        assert_eq!(frozen.cntvct_base, 0x1234_5678_9abc);
        assert_eq!(frozen.seq, cal.seq + 2);
        // SAFETY: `base` points to the live initialized `vvar` page.
        let observed = unsafe { read_vvar_consistent(base.cast::<VvarData>()) };
        assert_eq!(observed, frozen);

        // 2. Re-calibrate, then inject calibration failure (`calibrate_fn -> None`) in
        //    `calibrate_from_host_with_tsc`: MUST switch to fallback `(0, 0)`, skip `RDTSC`,
        //    preserve `cntvct_base`, and return `Err(VvarError::InvalidFrequency)`.
        let cal2 = updater
            .calibrate(
                2_000_000_000,
                1_700_000_001_000_000_000,
                0xdead_beef_0000,
                3_000_000_000,
            )
            .expect("re-calibrate");
        assert_ne!(cal2.mult, 0);
        let err = updater.calibrate_from_host_with_tsc(
            &host,
            |_| None,
            || {
                panic!(
                    "calibrate_from_host_with_tsc must not read RDTSC when calibration returns None"
                )
            },
        );
        assert_eq!(err, Err(VvarError::InvalidFrequency));
        // SAFETY: `base` points to the live initialized `vvar` page.
        let after = unsafe { read_vvar_consistent(base.cast::<VvarData>()) };
        assert_eq!(after.mult, 0);
        assert_eq!(after.shift, 0);
        assert_eq!(after.cntvct_base, 0xdead_beef_0000);
        assert_eq!(after.seq, cal2.seq + 2);

        // 3. Injected leaf `0x15` frequency + deterministic mock `RDTSC` happy path on
        //    `calibrate_from_host_with_tsc`: verifies midpoint `cntvct_base`, exact
        //    `cntfrq_hz`, and non-zero `(mult, shift)` published to the `vvar` page.
        let leaf15_hz = tsc_hz_from_cpuid_leaf15(2, 200, 24_000_000).expect("2.4 GHz");
        let mut mock_tsc = [10_000_000u64, 10_000_200u64].into_iter();
        let cal3 = updater
            .calibrate_from_host_with_tsc(
                &host,
                |_| Some(leaf15_hz),
                || mock_tsc.next().expect("two bracketed RDTSC reads"),
            )
            .expect("happy-path injected leaf15 calibration");
        assert_eq!(cal3.cntfrq_hz, 2_400_000_000);
        assert_eq!(cal3.cntvct_base, 10_000_100);
        assert_ne!(cal3.mult, 0);
        assert_ne!(cal3.shift, 0);
        assert_eq!(cal3.seq, after.seq + 2);
        // SAFETY: `base` points to the live initialized `vvar` page.
        let observed3 = unsafe { read_vvar_consistent(base.cast::<VvarData>()) };
        assert_eq!(observed3, cal3);
    }
    host.release_region(region.id).expect("release_region");
}
