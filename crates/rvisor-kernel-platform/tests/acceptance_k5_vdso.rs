//! Acceptance tests and head-to-head benchmark for Package K5:
//! arm64 Linux vDSO (`linux-vdso.so.1`) and seqlock-protected `vvar` data page.
//!
//! - Cross-platform unit tests run on macOS, Linux x86-64, and Linux arm64.
//! - Live guest execution tests run on Linux arm64 (`cargo xtask linux-test rvisor-kernel-platform acceptance_k5_vdso`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ET_DYN, EV_CURRENT, PF_R, PF_X, PT_DYNAMIC,
    PT_LOAD,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, SIGRETURN_TRAMPOLINE_BYTES};
use rvisor_kernel_core::{GuestRange, PlatformError};
use rvisor_kernel_platform::ptrace::validate_guest_range;
use rvisor_kernel_platform::vdso::arm64::{
    ARM64_VDSO_PAGE, ARM64_VDSO_SONAME, ARM64_VDSO_VERSION, ARM64_VVAR_PAGE, SYM_CLOCK_GETRES,
    SYM_CLOCK_GETTIME, SYM_GETTIMEOFDAY, SYM_RT_SIGRETURN, build_arm64_vdso_image,
};
use rvisor_kernel_platform::vdso::{
    PooledVvar, VDSO_PAGE_SIZE, VvarData, VvarError, VvarPage, VvarUpdater, compute_mult_shift,
    elf_sysv_hash, lookup_vdso_soname, lookup_vdso_symbol, ticks_to_nanos, ticks_to_nanos_ceil,
    vdso_page_for_layout, vvar_page_for_layout,
};

// ============================================================================
// Cross-platform unit tests (macOS, Linux x86-64, Linux arm64)
// ============================================================================

#[test]
fn k5_vdso_elf64_headers_dynamic_hash_and_symbol_resolution() {
    let img = build_arm64_vdso_image();
    assert_eq!(img.len(), VDSO_PAGE_SIZE);

    let r_u16 = |off: usize| u16::from_le_bytes(img[off..off + 2].try_into().unwrap());
    let r_u32 = |off: usize| u32::from_le_bytes(img[off..off + 4].try_into().unwrap());
    let r_u64 = |off: usize| u64::from_le_bytes(img[off..off + 8].try_into().unwrap());

    // 1. Verify Elf64_Ehdr.
    assert_eq!(&img[0..4], &ELF_MAGIC);
    assert_eq!(img[4], ELFCLASS64);
    assert_eq!(img[5], ELFDATA2LSB);
    assert_eq!(img[6], EV_CURRENT);
    assert_eq!(r_u16(16), ET_DYN);
    assert_eq!(r_u16(18), EM_AARCH64);
    let e_phoff = r_u64(32) as usize;
    assert_eq!(e_phoff, 64);
    assert_eq!(r_u16(52), 64);
    assert_eq!(r_u16(54), 56);
    assert_eq!(r_u16(56), 2);

    // 2. Verify PT_LOAD (RX) and PT_DYNAMIC (R).
    let ph0 = e_phoff;
    let ph1 = ph0 + 56;
    assert_eq!(r_u32(ph0), PT_LOAD);
    assert_eq!(r_u32(ph0 + 4), PF_R | PF_X);
    assert_eq!(r_u64(ph0 + 32), VDSO_PAGE_SIZE as u64);
    assert_eq!(r_u32(ph1), PT_DYNAMIC);
    assert_eq!(r_u32(ph1 + 4), PF_R);

    let dyn_off = r_u64(ph1 + 8) as usize;
    let dyn_sz = r_u64(ph1 + 32) as usize;

    // 3. Verify DT_SONAME and GNU symbol versioning tags (DT_VERSYM, DT_VERDEF, DT_VERDEFNUM).
    assert_eq!(lookup_vdso_soname(&img), Some(ARM64_VDSO_SONAME));

    const DT_NULL: u64 = 0;
    const DT_STRTAB: u64 = 5;
    const DT_STRSZ: u64 = 10;
    const DT_VERSYM: u64 = 0x6FFF_FFF0;
    const DT_VERDEF: u64 = 0x6FFF_FFFC;
    const DT_VERDEFNUM: u64 = 0x6FFF_FFFD;
    const VER_FLG_BASE: u16 = 1;

    let mut strtab_off = None;
    let mut strsz = None;
    let mut versym_off = None;
    let mut verdef_off = None;
    let mut verdefnum = None;

    for i in 0..(dyn_sz / 16) {
        let tag = r_u64(dyn_off + i * 16);
        let val = r_u64(dyn_off + i * 16 + 8);
        match tag {
            DT_NULL => break,
            DT_STRTAB => strtab_off = Some(val as usize),
            DT_STRSZ => strsz = Some(val as usize),
            DT_VERSYM => versym_off = Some(val as usize),
            DT_VERDEF => verdef_off = Some(val as usize),
            DT_VERDEFNUM => verdefnum = Some(val),
            _ => {}
        }
    }

    let strtab_off = strtab_off.expect("DT_STRTAB");
    let strsz = strsz.expect("DT_STRSZ");
    let versym_off = versym_off.expect("DT_VERSYM");
    let verdef_off = verdef_off.expect("DT_VERDEF");
    assert_eq!(verdefnum, Some(2), "DT_VERDEFNUM must be 2");

    let strtab = &img[strtab_off..strtab_off + strsz];
    let cstr_at = |off: usize| -> &str {
        let end = strtab[off..].iter().position(|&b| b == 0).unwrap();
        core::str::from_utf8(&strtab[off..off + end]).unwrap()
    };

    // `.gnu.version`: 6 entries = [0 (*local*), 2, 2, 2, 2, 2]
    let versyms: Vec<u16> = (0..6).map(|i| r_u16(versym_off + i * 2)).collect();
    assert_eq!(versyms, vec![0, 2, 2, 2, 2, 2]);

    // `.gnu.version_d`: Entry 0 (BASE "linux-vdso.so.1", hash 0x0deebfa1) +
    // Entry 1 ("LINUX_2.6.39", hash 0x075fcb89).
    assert_eq!(elf_sysv_hash(ARM64_VDSO_SONAME.as_bytes()), 0x0DEE_BFA1);
    assert_eq!(elf_sysv_hash(ARM64_VDSO_VERSION.as_bytes()), 0x075F_CB89);

    assert_eq!(r_u16(verdef_off), 1); // vd_version
    assert_eq!(r_u16(verdef_off + 2), VER_FLG_BASE); // vd_flags
    assert_eq!(r_u16(verdef_off + 4), 1); // vd_ndx
    assert_eq!(r_u16(verdef_off + 6), 1); // vd_cnt
    assert_eq!(r_u32(verdef_off + 8), 0x0DEE_BFA1); // vd_hash
    let vd0_aux = r_u32(verdef_off + 12) as usize;
    let vd0_next = r_u32(verdef_off + 16) as usize;
    assert_eq!(vd0_aux, 20);
    assert_eq!(vd0_next, 28);
    assert_eq!(
        cstr_at(r_u32(verdef_off + vd0_aux) as usize),
        ARM64_VDSO_SONAME
    );
    assert_eq!(r_u32(verdef_off + vd0_aux + 4), 0);

    let vd1 = verdef_off + vd0_next;
    assert_eq!(r_u16(vd1), 1); // vd_version
    assert_eq!(r_u16(vd1 + 2), 0); // vd_flags
    assert_eq!(r_u16(vd1 + 4), 2); // vd_ndx
    assert_eq!(r_u16(vd1 + 6), 1); // vd_cnt
    assert_eq!(r_u32(vd1 + 8), 0x075F_CB89); // vd_hash
    let vd1_aux = r_u32(vd1 + 12) as usize;
    assert_eq!(vd1_aux, 20);
    assert_eq!(r_u32(vd1 + 16), 0); // vd_next == 0 (end of list)
    assert_eq!(cstr_at(r_u32(vd1 + vd1_aux) as usize), ARM64_VDSO_VERSION);
    assert_eq!(r_u32(vd1 + vd1_aux + 4), 0);

    // 4. Resolve all 4 exported __kernel_* function symbols via SysV .hash / .dynsym lookup.
    let sigret = lookup_vdso_symbol(&img, SYM_RT_SIGRETURN).expect("__kernel_rt_sigreturn");
    let gettime = lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).expect("__kernel_clock_gettime");
    let getres = lookup_vdso_symbol(&img, SYM_CLOCK_GETRES).expect("__kernel_clock_getres");
    let gtod = lookup_vdso_symbol(&img, SYM_GETTIMEOFDAY).expect("__kernel_gettimeofday");

    for off in [sigret, gettime, getres, gtod] {
        assert_eq!(
            off % 16,
            0,
            "function offset {off:#x} should be 16B aligned"
        );
        assert!(off > 0 && (off as usize) < VDSO_PAGE_SIZE);
    }
    assert!(sigret < gettime && gettime < getres && getres < gtod);

    // __kernel_rt_sigreturn must start with exact `mov x8, #139; svc #0` followed by `udf #0` padding.
    let sigret_idx = sigret as usize;
    assert_eq!(
        &img[sigret_idx..sigret_idx + SIGRETURN_TRAMPOLINE_BYTES.len()],
        &SIGRETURN_TRAMPOLINE_BYTES
    );
    assert_eq!(
        &img[sigret_idx + 8..sigret_idx + 16],
        &[0u8; 8],
        "padding after __kernel_rt_sigreturn must be `udf #0` (0x0000_0000)"
    );

    // 5. Non-function / SHN_ABS version symbols (`LINUX_2.6.39`), missing symbols, and
    //    malformed images cleanly return None.
    assert_eq!(
        lookup_vdso_symbol(&img, ARM64_VDSO_VERSION),
        None,
        "SHN_ABS STT_OBJECT version tag must not resolve as a callable vDSO symbol"
    );
    assert_eq!(lookup_vdso_symbol(&img, "__kernel_does_not_exist"), None);
    assert_eq!(lookup_vdso_symbol(&img, ""), None);
    assert_eq!(lookup_vdso_symbol(&img[..32], SYM_CLOCK_GETTIME), None);

    let mut bad_magic = img;
    bad_magic[0] = 0;
    assert_eq!(lookup_vdso_symbol(&bad_magic, SYM_CLOCK_GETTIME), None);

    let mut bad_type = img;
    bad_type[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    assert_eq!(lookup_vdso_symbol(&bad_type, SYM_CLOCK_GETTIME), None);

    // Malformed cyclic `.hash` chain must terminate cleanly (no infinite loop).
    let mut cyclic = img;
    // `.hash` sits at 0x0B0: [nbucket=7, nchain=6, buckets[7] (28B), chains[6] (24B)].
    // Force every bucket to point to sym 1 and chains[1] = 1 (self-cycle).
    let buckets_off = 0x0B0 + 8;
    let chains_off = buckets_off + 7 * 4;
    for b in 0..7usize {
        cyclic[buckets_off + b * 4..buckets_off + b * 4 + 4].copy_from_slice(&1u32.to_le_bytes());
    }
    cyclic[chains_off + 4..chains_off + 8].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(lookup_vdso_symbol(&cyclic, "__kernel_never_found"), None);
}

#[test]
fn k5_rule_h2_vdso_reserved_layout_and_range_validation() {
    assert_eq!(vvar_page_for_layout(&ARM64_LAYOUT), Some(ARM64_VVAR_PAGE));
    assert_eq!(vdso_page_for_layout(&ARM64_LAYOUT), Some(ARM64_VDSO_PAGE));
    assert_eq!(ARM64_VDSO_PAGE - ARM64_VVAR_PAGE, ARM64_LAYOUT.page_size);

    // Page 0 (sigreturn trampoline) is untouched and distinct from vvar & vdso.
    assert_eq!(
        ARM64_LAYOUT.sigreturn_trampoline_page,
        0x0000_7EFF_FFFF_0000
    );
    assert_eq!(ARM64_VVAR_PAGE, 0x0000_7EFF_FFFF_2000);
    assert_eq!(ARM64_VDSO_PAGE, 0x0000_7EFF_FFFF_3000);

    // Allowed fixed pages inside vdso_reserved: Page 0 (trampoline), Page 2 (vvar), Page 3 (vdso).
    assert_eq!(
        validate_guest_range(
            &ARM64_LAYOUT,
            GuestRange::new(ARM64_LAYOUT.sigreturn_trampoline_page, 4096)
        ),
        Ok(())
    );
    assert_eq!(
        validate_guest_range(&ARM64_LAYOUT, GuestRange::new(ARM64_VVAR_PAGE, 4096)),
        Ok(())
    );
    assert_eq!(
        validate_guest_range(&ARM64_LAYOUT, GuestRange::new(ARM64_VDSO_PAGE, 4096)),
        Ok(())
    );

    // Page 1 guard page MUST remain rejected (preserves R3 acceptance test verbatim).
    assert_eq!(
        validate_guest_range(
            &ARM64_LAYOUT,
            GuestRange::new(ARM64_LAYOUT.sigreturn_trampoline_page + 4096, 4096)
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Multi-page mapping combining vvar + vdso MUST be rejected (distinct RO vs RX VMAs).
    assert_eq!(
        validate_guest_range(&ARM64_LAYOUT, GuestRange::new(ARM64_VVAR_PAGE, 8192)),
        Err(PlatformError::InvalidAddress)
    );

    // Unallocated tail pages inside vdso_reserved (Pages 4..15) MUST be rejected.
    for page_idx in 4..16u64 {
        let addr = ARM64_LAYOUT.sigreturn_trampoline_page + page_idx * 4096;
        assert_eq!(
            validate_guest_range(&ARM64_LAYOUT, GuestRange::new(addr, 4096)),
            Err(PlatformError::InvalidAddress),
            "unallocated vdso_reserved page {page_idx} ({addr:#x}) must be rejected"
        );
    }

    // low_reserved and stub_reserved remain strictly rejected.
    assert_eq!(
        validate_guest_range(&ARM64_LAYOUT, GuestRange::new(0, 4096)),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        validate_guest_range(
            &ARM64_LAYOUT,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096)
        ),
        Err(PlatformError::InvalidAddress)
    );
}

#[test]
fn k5_vvar_calibration_precision_and_overflow_across_frequencies() {
    assert_eq!(compute_mult_shift(0), None);

    let freqs_hz: &[(u64, bool)] = &[
        (24_000_000, false),   // Apple Silicon / ARMv8.6-A (125/3 ns/tick)
        (19_200_000, false),   // 19.2 MHz ARM SoC
        (25_000_000, true),    // 25 MHz (exact 40 ns/tick)
        (50_000_000, true),    // 50 MHz (exact 20 ns/tick)
        (62_500_000, true),    // 62.5 MHz (exact 16 ns/tick)
        (100_000_000, true),   // 100 MHz (exact 10 ns/tick)
        (1_000_000_000, true), // 1 GHz (exact 1 ns/tick)
        (1, true),             // Extreme low frequency (1 Hz)
    ];

    let page = VvarPage::new();
    // SAFETY: `page` stays alive and exclusively written by `updater` for the test scope.
    let mut updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("updater");
    assert_eq!(
        updater.calibrate(1000, 2000, 100, 0),
        Err(VvarError::InvalidFrequency)
    );

    const TEN_YEARS_SECS: u64 = 10 * 365 * 86_400 + 2 * 86_400; // ~10 years including leap days

    for &(freq, is_exact_divisor) in freqs_hz {
        let (mult, shift) = compute_mult_shift(freq).expect("valid mult/shift");
        assert!(mult >= 1);
        assert!(
            (1..=63).contains(&shift),
            "freq={freq}: shift={shift} must be in 1..=63"
        );

        // 0 ticks -> 0 ns.
        assert_eq!(ticks_to_nanos(0, mult, shift), 0);
        assert_eq!(ticks_to_nanos_ceil(0, mult, shift), 0);

        // Short & medium deltas: 1 tick, 1 us, 1 ms, 1 s -> <= 1 ns error relative to exact floor.
        let test_ticks = [1u64, (freq / 1_000_000).max(1), (freq / 1_000).max(1), freq];
        for ticks in test_ticks {
            let approx_ns = ticks_to_nanos(ticks, mult, shift);
            let exact_floor_ns = (((ticks as u128) * 1_000_000_000u128) / (freq as u128)) as u64;
            let diff = approx_ns.abs_diff(exact_floor_ns);
            assert!(
                diff <= 1,
                "freq={freq} ticks={ticks}: approx={approx_ns} exact={exact_floor_ns} diff={diff} > 1 ns"
            );
            assert!(ticks_to_nanos(ticks + 1, mult, shift) >= approx_ns);
        }

        // Huge delta: 10 years -> ZERO overflow in u128->u64!
        let ten_year_ticks = TEN_YEARS_SECS.saturating_mul(freq);
        let approx_10y_ns = ticks_to_nanos(ten_year_ticks, mult, shift);
        let exact_10y_ns = (((ten_year_ticks as u128) * 1_000_000_000u128) / (freq as u128)) as u64;
        if is_exact_divisor {
            assert_eq!(
                approx_10y_ns, exact_10y_ns,
                "exact frequency {freq} Hz must have 0 ns error even over 10 years"
            );
        } else {
            let rel_err = (approx_10y_ns.abs_diff(exact_10y_ns) as f64) / (exact_10y_ns as f64);
            assert!(
                rel_err < 2.5e-10,
                "freq={freq} 10y relative error {rel_err:.3e} exceeded 0.25 ppb"
            );
        }

        // Extreme delta overflow saturation: `u64::MAX` ticks at 24 MHz (~24,000 years!)
        // must saturate cleanly to `u64::MAX` instead of truncating/wrapping.
        if freq < 1_000_000_000 {
            assert_eq!(
                ticks_to_nanos_ceil(u64::MAX, mult, shift),
                u64::MAX,
                "ticks_to_nanos_ceil must saturate on overflow for freq={freq}"
            );
            assert_eq!(
                ticks_to_nanos(u64::MAX, mult, shift),
                u64::MAX,
                "ticks_to_nanos must saturate on overflow for freq={freq}"
            );
        }

        // Verify VvarUpdater::calibrate publishes the exact same (mult, shift, cntfrq_hz).
        let snap = updater
            .calibrate(1_000_000, 1_700_000_000_000_000_000, 500, freq)
            .expect("calibrate");
        assert_eq!(snap.mult, mult);
        assert_eq!(snap.shift, shift);
        assert_eq!(snap.cntfrq_hz, freq);
        assert!(snap.is_calibrated());
    }
}

#[test]
fn k5_vvar_monotonic_clamping_never_steps_backward() {
    let freq = 24_000_000u64; // fractional ns/tick (41.666... ns/tick)
    let page = VvarPage::new();
    // SAFETY: `page` stays alive and exclusively written by `updater`.
    let mut updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("updater");

    let c0 = 1_000_000u64;
    let m0 = 50_000_000_000u64;
    let r0 = 1_700_000_000_000_000_000u64;
    let mut prev = updater.calibrate(m0, r0, c0, freq).expect("cal 0");

    // Step through 200 consecutive ticks on 24 MHz while injecting severe backward host skew
    // (-100 ms, -1 ms, -1 ns, 0 ns). Verify that for EVERY future counter reading `c >= c_cal`,
    // `new_snap.monotonic_at(c) >= prev.monotonic_at(c)` — NEVER even a 1 ns dip!
    for step in 1..=200u64 {
        let c_cal = c0 + step;
        let extrapolated_prev = prev.monotonic_at(c_cal);
        let skewed_host_mono = match step % 4 {
            0 => extrapolated_prev.saturating_sub(100_000_000), // -100 ms backward skew
            1 => extrapolated_prev.saturating_sub(1_000_000),   // -1 ms backward skew
            2 => extrapolated_prev.saturating_sub(1),           // -1 ns backward skew
            _ => extrapolated_prev,                             // exact boundary
        };
        let next = updater
            .calibrate(skewed_host_mono, r0 + step * 42, c_cal, freq)
            .expect("recalibrate");
        assert!(next.mono_base_ns >= extrapolated_prev);
        assert_eq!(next.mono_clamp_ns, next.mono_base_ns);

        // Verify across 32 ticks forward from `c_cal` that fractional rounding never dips!
        for ahead in 0..32u64 {
            let c_test = c_cal + ahead;
            let t_old = prev.monotonic_at(c_test);
            let t_new = next.monotonic_at(c_test);
            assert!(
                t_new >= t_old,
                "backward monotonic step at step={step} ahead={ahead}: old={t_old} > new={t_new}"
            );
        }
        prev = next;
    }

    // Backward CLOCK_REALTIME adjustment (e.g. NTP step -3600s) MUST be allowed to step
    // backward while CLOCK_MONOTONIC stays monotonically clamped!
    let prev_clamp = prev.mono_clamp_ns;
    let ntp_back_real = r0 - 3_600_000_000_000;
    let after_ntp = updater
        .calibrate(prev_clamp - 5_000_000_000, ntp_back_real, c0 + 201, freq)
        .expect("ntp backward step");
    assert_eq!(
        after_ntp.real_base_ns, ntp_back_real,
        "CLOCK_REALTIME must reflect backward NTP adjustment"
    );
    assert!(
        after_ntp.mono_base_ns >= prev.monotonic_at(c0 + 201),
        "CLOCK_MONOTONIC must stay monotonically clamped across backward NTP step"
    );

    // Same-host live-upgrade reattach via `from_existing_raw` preserves clamp, clone_gen,
    // and same-host counter domain.
    let clamp_before_reattach = after_ntp.mono_clamp_ns;
    let clone_gen = updater.bump_clone_generation();
    assert_eq!(clone_gen, 1);
    let _ = updater;
    // SAFETY: previous updater dropped; sole owner of `page`.
    let mut reattached =
        unsafe { VvarUpdater::from_existing_raw(page.as_mut_ptr()) }.expect("from_existing_raw");
    assert_eq!(reattached.clone_generation(), 1);
    assert!(reattached.mono_clamp_ns() >= clamp_before_reattach);
    let after_reattach = reattached
        .calibrate(0, ntp_back_real, c0 + 202, freq)
        .expect("calibrate after from_existing_raw");
    assert!(after_reattach.mono_base_ns >= after_ntp.monotonic_at(c0 + 202));
    assert_eq!(after_reattach.clone_generation, 1);
}

#[test]
fn k5_vvar_tracking_follows_off_nominal_clock_without_drift_or_backward_steps() {
    let nominal = 24_000_000u64;
    let c0 = 5_000_000u64;
    let m0 = 7_000_000_000u64;
    for ppm in [-200i64, -3, 0, 3, 200] {
        let host_at = |c: u64, jitter: u64| -> u64 {
            let ticks = u128::from(c - c0);
            let ns = ticks * 1_000_000_000 * (1_000_000 + ppm) as u128
                / (u128::from(nominal) * 1_000_000);
            (u128::from(m0) + ns) as u64 + jitter
        };
        let page = VvarPage::new();
        // SAFETY: `page` stays alive and exclusively written by `updater`.
        let mut updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("updater");
        let mut prev = updater
            .recalibrate_tracking(host_at(c0, 40), 0, c0, nominal, || c0, |_| {})
            .expect("first");
        // One hour of 1 s recalibrations with 0..80 ns sampling jitter, publishing up to
        // 2 ms of counter after the sample (a preempted warden thread).
        for step in 1..=3600u64 {
            let c = c0 + step * nominal;
            let published = c + (step * 104_729) % 48_000;
            let next = updater
                .recalibrate_tracking(
                    host_at(c, (step * 7919) % 81),
                    0,
                    c,
                    nominal,
                    || published,
                    |_| {},
                )
                .expect("recalibrate");
            assert_eq!(next.cntvct_base, published);
            // Readers that finished on the old line sampled at most `published`.
            assert!(
                next.monotonic_at(published) >= prev.monotonic_at(published),
                "ppm={ppm} step={step}: backward step"
            );
            prev = next;
        }
        let c_end = c0 + 3601 * nominal;
        let lead = i128::from(prev.monotonic_at(c_end)) - i128::from(host_at(c_end, 40));
        assert!(
            lead.abs() < 20_000,
            "ppm={ppm}: vDSO drifted {lead} ns from the tracked clock after 1 h"
        );
    }
}

#[test]
fn k5_vvar_tracking_gives_back_a_lead_and_adopts_a_far_off_rate_smoothly() {
    // The nominal frequency is an estimate 2000 ppm low (beyond `TRACKING_MAX_PPM`), so
    // the first interval runs the guest fast and builds a ~2 ms lead. Tracking must adopt
    // the measured rate, slew the lead away, and never step monotonic or realtime back.
    let true_hz = 2_500_000_000u64;
    let nominal = true_hz - true_hz / 500;
    let (c0, m0, wall) = (1u64 << 40, 9_000_000_000u64, 1_700_000_000_000_000_000u64);
    let host_at = |c: u64| m0 + (u128::from(c - c0) * 1_000_000_000 / u128::from(true_hz)) as u64;
    let page = VvarPage::new();
    // SAFETY: `page` stays alive and exclusively written by `updater`.
    let mut updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("updater");
    let mut prev = updater
        .recalibrate_tracking(m0, wall, c0, nominal, || c0, |_| {})
        .expect("first");
    let mut leads = Vec::new();
    for step in 1..=60u64 {
        let c = c0 + step * true_hz;
        let published = c + 20_000;
        let next = updater
            .recalibrate_tracking(
                host_at(c),
                wall + host_at(c) - m0,
                c,
                nominal,
                || published,
                |_| {},
            )
            .expect("recalibrate");
        assert!(
            next.monotonic_at(published) >= prev.monotonic_at(published),
            "step {step}: monotonic stepped back"
        );
        assert!(
            next.realtime_at(published) >= prev.realtime_at(published),
            "step {step}: realtime stepped back"
        );
        leads.push(i128::from(next.monotonic_at(published)) - i128::from(host_at(published)));
        prev = next;
    }
    assert!(
        leads[0] > 1_000_000,
        "expected a first-interval lead: {leads:?}"
    );
    let last = *leads.last().unwrap();
    assert!(last.abs() < 20_000, "lead not given back: {leads:?}");
    let real_lead = i128::from(prev.realtime_at(c0 + 61 * true_hz))
        - i128::from(wall + host_at(c0 + 61 * true_hz) - m0);
    assert!(real_lead.abs() < 20_000, "realtime lead {real_lead} ns");
}

#[test]
fn k5_vvar_tracking_falls_back_when_the_counter_rate_is_far_from_nominal() {
    let nominal = 24_000_000u64;
    let true_hz = nominal + nominal * 3 / 100;
    let page = VvarPage::new();
    // SAFETY: `page` stays alive and exclusively written by `updater`.
    let mut updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("updater");
    updater
        .recalibrate_tracking(1_000_000_000, 0, 100, nominal, || 100, |_| {})
        .expect("first");
    let c = 100 + 2 * true_hz;
    assert_eq!(
        updater.recalibrate_tracking(3_000_000_000, 0, c, nominal, || c, |_| {}),
        Err(VvarError::InvalidFrequency)
    );
    assert!(
        !page.snapshot().is_calibrated(),
        "page must trap after a 3% rate error"
    );
}

#[test]
fn k5_vvar_tracking_fallback_switch_never_steps_monotonic_back() {
    // The counter runs 3% faster than nominal, so the first second's line ends ~30 ms
    // ahead of the tracked clock. When the rate check trips, the syscall clock the guest
    // falls back to must already be at or past the last fast-path reading.
    let nominal = 24_000_000u64;
    let true_hz = nominal + nominal * 3 / 100;
    let (c0, m0) = (100u64, 1_000_000_000u64);
    let host_at = |c: u64| m0 + (u128::from(c - c0) * 1_000_000_000 / u128::from(true_hz)) as u64;
    let page = VvarPage::new();
    // SAFETY: `page` stays alive and exclusively written by `updater`.
    let mut updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("updater");
    let fast = updater
        .recalibrate_tracking(m0, 0, c0, nominal, || c0, |_| {})
        .expect("first");
    let c = c0 + true_hz;
    // The switch is published 100 us of counter after the sample; a reader can have
    // finished on the old line at any counter value up to then.
    let published = c + true_hz / 10_000;
    let last_fast_read = fast.monotonic_at(published);
    assert!(last_fast_read > host_at(published) + 25_000_000);

    // The caller's part: its syscall clock is the tracked clock plus an offset.
    let syscall_offset = std::cell::Cell::new(0u64);
    let raise = |floor: u64| syscall_offset.set(floor.saturating_sub(host_at(published)));
    assert_eq!(
        updater.recalibrate_tracking(host_at(c), 0, c, nominal, || published, raise),
        Err(VvarError::InvalidFrequency)
    );
    assert!(!page.snapshot().is_calibrated());
    let first_syscall_read = host_at(published) + syscall_offset.get();
    assert!(
        first_syscall_read >= last_fast_read,
        "CLOCK_MONOTONIC stepped back {} ns across the fallback switch",
        last_fast_read - first_syscall_read
    );
    assert_eq!(updater.mono_clamp_ns(), first_syscall_read);

    // Still tripped a second later: nothing more to raise.
    let c2 = c + true_hz;
    assert_eq!(
        updater.recalibrate_tracking(host_at(c2), 0, c2, nominal, || c2, |_| panic!("raised")),
        Err(VvarError::InvalidFrequency)
    );
}

#[test]
fn k5_vvar_leaving_fallback_never_starts_behind_the_syscall_clock() {
    // The counter runs 0.9% slower than nominal (inside the tolerance), so nominal
    // under-estimates the time between the clock sample and the publish. Guests in
    // fallback read the syscall clock itself up to the publish, so the new line must
    // start at or above it, with a 2 ms and with no sample-to-publish delay.
    let nominal = 2_500_000_000u64;
    let true_hz = nominal - nominal * 9 / 1000;
    let (c0, m0) = (1u64 << 40, 5_000_000_000u64);
    let offset = std::cell::Cell::new(0u64);
    let syscall_at = |c: u64| {
        let ns = (u128::from(c - c0) * 1_000_000_000).div_ceil(u128::from(true_hz));
        m0 + ns as u64 + offset.get()
    };
    let page = VvarPage::new();
    // SAFETY: `page` stays alive and exclusively written by `updater`.
    let mut updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("updater");
    for (step, delay) in [(0u64, 5_000_000u64), (1, 0), (2, 5_000_000)] {
        let c = c0 + step * (true_hz / 4);
        let published = c + delay;
        let line = updater
            .recalibrate_tracking(syscall_at(c), 0, c, nominal, || published, |_| {})
            .expect("calibrate");
        assert!(
            line.monotonic_at(published) >= syscall_at(published),
            "step {step}: line starts {} ns behind the syscall clock",
            syscall_at(published) - line.monotonic_at(published)
        );
        // Back to fallback 10 ms later, as a snapshot freeze does.
        let later = published + true_hz / 100;
        updater.fall_back_with(
            || later,
            |floor| offset.set(offset.get() + floor.saturating_sub(syscall_at(later))),
        );
        assert!(syscall_at(later) >= line.monotonic_at(later), "step {step}");
    }
}

#[test]
fn k5_vvar_seeded_seqlock_never_matches_a_page_that_started_at_zero() {
    let start = |seed: Option<u32>| {
        let page = VvarPage::new();
        // SAFETY: `page` stays alive and exclusively written by `updater`.
        let mut updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("updater");
        if let Some(seed) = seed {
            updater.seed_seq(seed);
        }
        updater.set_clone_generation(1);
        updater
            .calibrate(5_000, 6_000, 100, 24_000_000)
            .expect("calibrate")
            .seq
    };
    // Every unseeded page is at the same sequence number once it is calibrated.
    assert_eq!(start(None), 4);
    assert_eq!(start(Some(0x8000_0007)), 0x8000_000a);
}

#[test]
fn k5_pooled_vvar_writes_into_its_extent_and_keeps_it_resident() {
    // Any working host will do if another test in this binary installed one first.
    let _ = rvisor_kernel_core::init_host(Box::leak(Box::new(
        rvisor_kernel_platform::PortableHost::new(),
    )));
    let pool = Arc::new(rvisor_kernel_frames::ExtentPool::new());

    let two = pool.alloc_extent(2).expect("two pages");
    assert!(PooledVvar::new(Arc::clone(&pool), two).is_err());
    pool.release_range(two).expect("release");

    let slice = pool.alloc_extent(1).expect("vvar page");
    let mut vvar = PooledVvar::new(Arc::clone(&pool), slice).expect("pooled vvar");
    assert_eq!(pool.page_refcount(slice.extent, 0), 2);
    let data = vvar
        .updater_mut()
        .calibrate(5_000, 6_000, 100, 24_000_000)
        .expect("calibrate");
    assert_eq!(pool.read_u32(slice.extent, 0x20).unwrap(), data.mult);
    assert_eq!(pool.read_u64(slice.extent, 0x10).unwrap(), 5_000);

    // The updater's own reference keeps the page alive after its allocator lets go.
    pool.release_range(slice).expect("release");
    vvar.updater_mut().set_clone_generation(7);
    assert_eq!(pool.read_u64(slice.extent, 0x30).unwrap(), 7);
    drop(vvar);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn k5_vvar_cross_host_snapshot_restore_prevents_clock_corruption() {
    // Source host: 24 MHz counter starting at 10_000 ticks, mono = 50s.
    let src_freq = 24_000_000u64;
    let page = VvarPage::new();
    // SAFETY: `page` stays alive and exclusively written by one updater at a time.
    let mut src_updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("src updater");
    src_updater
        .calibrate(50_000_000_000, 1_700_000_000_000_000_000, 10_000, src_freq)
        .expect("src calibrate");
    assert_eq!(src_updater.bump_clone_generation(), 1);

    // Guest executes for 1 second on source host (24_000_000 ticks -> counter = 24_010_000).
    // Warden pauses guest and freezes vvar before capturing snapshot.
    let frozen = src_updater.freeze_for_snapshot(24_010_000);
    assert!(
        frozen.mono_clamp_ns >= 51_000_000_000,
        "freeze_for_snapshot must advance mono_clamp_ns to source guest's current time"
    );
    assert_eq!(frozen.mono_base_ns, frozen.mono_clamp_ns);
    assert_eq!(frozen.cntvct_base, 24_010_000);
    assert!(frozen.is_calibrated()); // Source sandbox could still resume at full vDSO speed.
    let _ = src_updater;

    // Destination Host A: MUCH HIGHER CNTVCT_EL0 (+10^15 ticks -> would corrupt mono forward
    // by ~482 days if subtracted against source cntvct_base!) AND different CNTFRQ_EL0 (100 MHz).
    // SAFETY: previous updater consumed; sole writer to `page`.
    let mut dest_a =
        unsafe { VvarUpdater::from_restored_raw(page.as_mut_ptr()) }.expect("from_restored_raw A");
    let pre_cal_a = page.snapshot();
    assert_eq!(
        pre_cal_a.mult, 0,
        "from_restored_raw must enable syscall fallback until calibrated"
    );
    assert_eq!(pre_cal_a.shift, 0);
    assert_eq!(dest_a.clone_generation(), 1);
    assert_eq!(dest_a.mono_clamp_ns(), frozen.mono_clamp_ns);

    let dest_a_mono = 60_000_000_000u64;
    let dest_a_cntvct = 1_000_000_000_000_000u64; // +10^15 ticks!
    let dest_a_freq = 100_000_000u64;
    let cal_a = dest_a
        .calibrate(
            dest_a_mono,
            1_700_000_010_000_000_000,
            dest_a_cntvct,
            dest_a_freq,
        )
        .expect("dest A calibrate");
    assert_eq!(
        cal_a.mono_base_ns, dest_a_mono,
        "cross-host restore MUST NOT extrapolate foreign CNTVCT_EL0 (+10^15 ticks -> +482 days!)"
    );
    assert!(cal_a.mono_base_ns >= frozen.mono_clamp_ns);
    assert_eq!(cal_a.cntvct_base, dest_a_cntvct);
    assert_eq!(cal_a.cntfrq_hz, dest_a_freq);
    assert_eq!(cal_a.clone_generation, 1);

    // Frequency change guard inside `calibrate()`: even without `from_restored_raw`,
    // changing `counter_freq_hz` must NOT extrapolate using the old frequency's (mult, shift).
    let freq_switch = dest_a
        .calibrate(
            65_000_000_000,
            1_700_000_015_000_000_000,
            dest_a_cntvct + 1_000_000_000_000_000,
            50_000_000,
        )
        .expect("freq switch calibrate");
    assert_eq!(
        freq_switch.mono_base_ns, 65_000_000_000,
        "different counter_freq_hz must not extrapolate against previous domain's counter"
    );
    let _ = dest_a;

    // Destination Host B: LOWER host CLOCK_MONOTONIC (1 ms) and LOWER CNTVCT_EL0 (500 ticks):
    // must clamp to `freq_switch.mono_clamp_ns` (never step backward!).
    // SAFETY: previous updater consumed; sole writer to `page`.
    let mut dest_b =
        unsafe { VvarUpdater::from_restored_raw(page.as_mut_ptr()) }.expect("from_restored_raw B");
    let cal_b = dest_b
        .calibrate(1_000_000, 1_700_000_020_000_000_000, 500, 62_500_000)
        .expect("dest B calibrate");
    assert_eq!(
        cal_b.mono_base_ns, freq_switch.mono_clamp_ns,
        "destination host with lower host_mono_ns must clamp at source mono_clamp_ns"
    );
    assert_eq!(cal_b.mono_clamp_ns, freq_switch.mono_clamp_ns);
}

#[test]
fn k5_vvar_clone_generation_and_odd_seqlock_torn_read_prevention() {
    // Wrap `VvarPage` in `Arc` BEFORE deriving the raw pointer for `VvarUpdater`
    // so the inner `Box<AlignedPage>` is never moved after capturing the raw pointer.
    let page = Arc::new(VvarPage::new());
    // SAFETY: `page` stays alive inside `Arc` (never moved) and `updater` is the sole writer.
    let mut updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("updater");

    let snap0 = updater
        .calibrate(1_000_000, 1_700_000_000_000_000_000, 100, 24_000_000)
        .expect("init cal");
    assert_eq!(snap0.clone_generation, 0);
    assert_eq!(snap0.seq, 2);

    for expected in 1..=5u64 {
        assert_eq!(updater.bump_clone_generation(), expected);
        let snap = page.snapshot();
        assert_eq!(snap.clone_generation, expected);
        assert_eq!(snap.seq % 2, 0);
    }

    // Odd seqlock MUST be rejected by non-blocking reader (prevents torn reads).
    let good_seq = page.snapshot().seq;
    page.store_raw_seq_for_test(good_seq | 1);
    assert_eq!(page.try_snapshot(), None);
    page.store_raw_seq_for_test(good_seq);
    assert!(page.try_snapshot().is_some());

    // Multi-threaded concurrent seqlock stress test:
    // Writer updates correlated fields (cntvct_base = k, mono = base + k*1000, real = mono + 777)
    // and bumps clone_generation; reader verifies ZERO torn snapshots across 10,000 updates!
    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicU64::new(0));

    let page_reader = Arc::clone(&page);
    let stop_reader = Arc::clone(&stop);
    let reads_reader = Arc::clone(&reads);

    let reader = thread::spawn(move || {
        let mut last_mono = 0u64;
        let mut last_gen = 0u64;
        while !stop_reader.load(Ordering::Relaxed) {
            let s: VvarData = page_reader.snapshot();
            assert_eq!(s.seq & 1, 0, "snapshot must always observe even seq");
            assert!(
                s.mono_base_ns >= last_mono,
                "monotonic decreased: {last_mono} -> {}",
                s.mono_base_ns
            );
            assert!(
                s.clone_generation >= last_gen,
                "clone_generation decreased: {last_gen} -> {}",
                s.clone_generation
            );
            if s.cntvct_base >= 1_000 {
                // Verify correlated fields belong to the SAME calibration generation (never torn!).
                let k = s.cntvct_base - 1_000;
                let expected_mono = 10_000_000_000u64 + k * 1_000_000;
                assert_eq!(s.mono_base_ns, expected_mono, "torn mono_base_ns");
                assert_eq!(s.real_base_ns, expected_mono + 777, "torn real_base_ns");
                assert_eq!(s.mono_clamp_ns, expected_mono, "torn mono_clamp_ns");
            }
            last_mono = s.mono_base_ns;
            last_gen = s.clone_generation;
            reads_reader.fetch_add(1, Ordering::Relaxed);
        }
    });

    // On a loaded runner the reader may not be scheduled before 10,000 writes finish:
    // wait for its first read, then keep writing until it has verified more snapshots.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while reads.load(Ordering::Relaxed) == 0 && std::time::Instant::now() < deadline {
        thread::yield_now();
    }
    let reads_before = reads.load(Ordering::Relaxed);
    let mut k = 0u64;
    while k < 10_000
        || (reads.load(Ordering::Relaxed) < reads_before + 100
            && std::time::Instant::now() < deadline)
    {
        let mono = 10_000_000_000u64 + k * 1_000_000;
        updater
            .calibrate(mono, mono + 777, 1_000 + k, 100_000_000)
            .expect("stress calibrate");
        if k.is_multiple_of(50) {
            updater.bump_clone_generation();
        }
        k += 1;
    }

    stop.store(true, Ordering::Relaxed);
    reader.join().expect("reader thread joined");
    assert!(
        reads.load(Ordering::Relaxed) > 0,
        "reader should have verified snapshots concurrently"
    );
}

// ============================================================================
// Live Linux arm64 execution tests & head-to-head benchmark inside PtracePlatform
// ============================================================================

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod arm64_live_tests {
    use super::*;
    use std::time::Instant;

    use rvisor_kernel_abi::time::{
        CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE, CLOCK_MONOTONIC_RAW,
        CLOCK_PROCESS_CPUTIME_ID, CLOCK_REALTIME, CLOCK_REALTIME_COARSE, Timespec,
    };
    use rvisor_kernel_arch::arm64::syscall::{
        SYS_CLOCK_GETRES, SYS_CLOCK_GETTIME, SYS_GETPID, SYS_RT_SIGRETURN,
    };
    use rvisor_kernel_arch::{CpuFeatures, FpState, Regs};
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::vdso::arm64::{
        install_arm64_vdso, read_cntfrq_el0, read_cntvct_el0,
    };
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    const SYS_GETTIMEOFDAY: u64 = 169;

    // Verified AArch64 guest harness sequences (assembled via GNU `as` + `objdump -d -r`, 0 relocs).
    const HARNESS_CALL_ONCE: [u32; 3] = [
        0xD63F_0260, // blr x19
        0xD280_1588, // mov x8, #172 (SYS_getpid sentinel)
        0xD400_0001, // svc #0
    ];

    const HARNESS_MONO_LOOP: [u32; 17] = [
        0x5280_0020, // mov  w0, #1 (CLOCK_MONOTONIC)
        0xAA14_03E1, // mov  x1, x20
        0xD63F_0260, // blr  x19
        0xB500_0120, // cbnz x0, .Lerr
        0xA940_6A99, // ldp  x25, x26, [x20]
        0xEB18_035F, // cmp  x26, x24
        0x5400_00C2, // b.hs .Lerr
        0x9B18_6B39, // madd x25, x25, x24, x26
        0xEB16_033F, // cmp  x25, x22
        0x5400_0063, // b.lo .Lerr
        0xAA19_03F6, // mov  x22, x25
        0x1400_0002, // b    .Lnext
        0x9100_06F7, // add  x23, x23, #1  (.Lerr)
        0xF100_06B5, // subs x21, x21, #1  (.Lnext)
        0x54FF_FE41, // b.ne .Lmono_loop
        0xD280_1588, // mov  x8, #172 (sentinel)
        0xD400_0001, // svc  #0
    ];

    const HARNESS_BENCH_VDSO_LOOP: [u32; 7] = [
        0x5280_0020, // mov  w0, #1 (CLOCK_MONOTONIC)
        0xAA14_03E1, // mov  x1, x20
        0xD63F_0260, // blr  x19
        0xF100_06B5, // subs x21, x21, #1
        0x54FF_FF81, // b.ne .Lbench_vdso_loop
        0xD280_1588, // mov  x8, #172 (sentinel)
        0xD400_0001, // svc  #0
    ];

    const HARNESS_BENCH_TRAP_LOOP: [u32; 3] = [
        0xD280_0E28, // mov  x8, #113 (SYS_clock_gettime)
        0xD400_0001, // svc  #0
        0x17FF_FFFE, // b    .Lbench_trap_loop
    ];

    const HARNESS_STR_X1_X0: [u32; 2] = [
        0xF900_0001, // str x1, [x0]
        0xD400_0001, // svc #0
    ];

    fn map_code(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        guest_addr: u64,
        insns: &[u32],
    ) -> HostRegion {
        let region = host.alloc_backing(4096).expect("alloc code");
        let dst = region.base as *mut u32;
        for (i, &w) in insns.iter().enumerate() {
            // SAFETY: `region.base` points to 4096 writable bytes in the warden.
            unsafe { dst.add(i).write_volatile(w) };
        }
        platform
            .map(
                space,
                GuestRange::new(guest_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: region.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code");
        region
    }

    fn map_rw_data(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        guest_addr: u64,
    ) -> HostRegion {
        let region = host.alloc_backing(4096).expect("alloc data");
        platform
            .map(
                space,
                GuestRange::new(guest_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: region.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map data");
        region
    }

    fn read_timespec(region: &HostRegion, offset: usize) -> Timespec {
        // SAFETY: `region.base + offset` is an aligned 16-byte slot inside the RW host region.
        unsafe { ((region.base + offset) as *const Timespec).read_volatile() }
    }

    #[test]
    fn k5_arm64_live_clock_gettime_monotonic_10000_zero_traps() {
        assert!(read_cntfrq_el0() > 0);
        let c1 = read_cntvct_el0();
        let c2 = read_cntvct_el0();
        assert!(c2 >= c1);

        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(501),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we tear down via `vdso.uninstall`.
        let vdso =
            unsafe { install_arm64_vdso(&host, &platform, space) }.expect("install_arm64_vdso");
        assert_eq!(vdso.vvar_guest_addr(), ARM64_VVAR_PAGE);
        assert_eq!(vdso.vdso_guest_addr(), ARM64_VDSO_PAGE);
        assert_eq!(vdso.vvar_region().len, VDSO_PAGE_SIZE);
        assert_eq!(vdso.vdso_region().len, VDSO_PAGE_SIZE);

        let img = build_arm64_vdso_image();
        let gettime_off = lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).unwrap();
        let gettime_addr = vdso.vdso_guest_addr() + gettime_off;

        let code_addr = 0x0000_0000_0050_0000u64;
        let fault_code_addr = 0x0000_0000_0051_0000u64;
        let data_addr = 0x0000_0000_0052_0000u64;

        let code = map_code(&host, &platform, space, code_addr, &HARNESS_MONO_LOOP);
        let fault_code = map_code(&host, &platform, space, fault_code_addr, &HARNESS_STR_X1_X0);
        let data = map_rw_data(&host, &platform, space, data_addr);

        // 1. Verify `vvar` is strictly READ-ONLY to guest code (write must fault!).
        let mut fault_regs = Regs::default();
        fault_regs.pt.pc = fault_code_addr;
        fault_regs.pt.x[0] = ARM64_VVAR_PAGE;
        fault_regs.pt.x[1] = 0xDEAD_BEEF;
        assert_eq!(
            platform.run(vcpu, space, &mut fault_regs),
            Ok(Exit::Fault {
                addr: ARM64_VVAR_PAGE,
                access: Access::UNKNOWN,
            })
        );

        // 2. Run 10,000 guest `__kernel_clock_gettime(CLOCK_MONOTONIC, &ts)` calls in ONE run!
        let host_before_ns = host.monotonic_nanos();
        let mut regs = Regs::default();
        regs.pt.pc = code_addr;
        regs.pt.x[19] = gettime_addr;
        regs.pt.x[20] = data_addr;
        regs.pt.x[21] = 10_000;
        regs.pt.x[22] = 0;
        regs.pt.x[23] = 0;
        regs.pt.x[24] = 1_000_000_000;

        let exit = platform.run(vcpu, space, &mut regs).expect("run");
        let host_after_ns = host.monotonic_nanos();

        // Exactly ONE sentinel syscall exit after all 10,000 vDSO calls -> ZERO traps!
        assert_eq!(exit, Exit::Syscall);
        assert_eq!(regs.pt.x[8], SYS_GETPID);
        assert_eq!(regs.pt.x[21], 0, "all 10,000 iterations must run");
        assert_eq!(
            regs.pt.x[23], 0,
            "zero non-zero returns, invalid tv_nsec, or backward jumps allowed"
        );

        let ts = read_timespec(&data, 0);
        assert!(ts.is_valid(), "invalid timespec: {ts:?}");
        let guest_final_ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
        assert_eq!(guest_final_ns, regs.pt.x[22]);

        // Guest monotonic clock tracks host monotonic clock within a few milliseconds.
        let lower = host_before_ns.saturating_sub(10_000_000);
        let upper = host_after_ns.saturating_add(10_000_000);
        assert!(
            (lower..=upper).contains(&guest_final_ns),
            "guest monotonic {guest_final_ns} outside host window [{lower}, {upper}]"
        );

        // Exercise `InstalledArm64Vdso::uninstall` on a live address space before dropping `space`.
        vdso.uninstall(&host, &platform, space)
            .expect("uninstall vdso");
        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(data.id).unwrap();
        host.release_region(fault_code.id).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    fn k5_arm64_live_realtime_coarse_getres_gettimeofday_and_fallbacks() {
        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(502),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we tear down via `vdso.release` after dropping `space`.
        let mut vdso =
            unsafe { install_arm64_vdso(&host, &platform, space) }.expect("install_arm64_vdso");
        let img = build_arm64_vdso_image();
        let sigret_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_RT_SIGRETURN).unwrap();
        let gettime_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).unwrap();
        let getres_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_CLOCK_GETRES).unwrap();
        let gtod_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_GETTIMEOFDAY).unwrap();

        let code_addr = 0x0000_0000_0054_0000u64;
        let data_addr = 0x0000_0000_0055_0000u64;
        let code = map_code(&host, &platform, space, code_addr, &HARNESS_CALL_ONCE);
        let data = map_rw_data(&host, &platform, space, data_addr);

        let call_vdso = |fn_addr: u64, x0: u64, x1: u64| -> (Exit, Regs) {
            let mut regs = Regs::default();
            regs.pt.pc = code_addr;
            regs.pt.x[19] = fn_addr;
            regs.pt.x[0] = x0;
            regs.pt.x[1] = x1;
            let exit = platform.run(vcpu, space, &mut regs).expect("run");
            (exit, regs)
        };

        // 1. CLOCK_REALTIME & CLOCK_REALTIME_COARSE (zero-trap).
        for clk in [CLOCK_REALTIME, CLOCK_REALTIME_COARSE] {
            let h0 = host.realtime_nanos();
            let (exit, regs) = call_vdso(gettime_addr, clk as u64, data_addr);
            let h1 = host.realtime_nanos();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_GETPID, "must not trap syscall");
            assert_eq!(regs.pt.x[0], 0);
            let ts = read_timespec(&data, 0);
            assert!(ts.is_valid());
            let g_ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
            assert!(
                g_ns >= h0.saturating_sub(10_000_000) && g_ns <= h1.saturating_add(10_000_000),
                "clk={clk}: guest realtime {g_ns} vs host [{h0}, {h1}]"
            );
        }

        // 2. CLOCK_MONOTONIC_COARSE (zero-trap).
        {
            let h0 = host.monotonic_nanos();
            let (exit, regs) = call_vdso(gettime_addr, CLOCK_MONOTONIC_COARSE as u64, data_addr);
            let h1 = host.monotonic_nanos();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_GETPID);
            assert_eq!(regs.pt.x[0], 0);
            let ts = read_timespec(&data, 0);
            assert!(ts.is_valid());
            let g_ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
            assert!(g_ns >= h0.saturating_sub(10_000_000) && g_ns <= h1.saturating_add(10_000_000));
        }

        // 3. __kernel_clock_getres for REALTIME/MONOTONIC (1 ns), COARSE (1 ms), and NULL res.
        for (clk, expected_nsec) in [
            (CLOCK_REALTIME, 1i64),
            (CLOCK_MONOTONIC, 1i64),
            (CLOCK_REALTIME_COARSE, 1_000_000i64),
            (CLOCK_MONOTONIC_COARSE, 1_000_000i64),
        ] {
            let (exit, regs) = call_vdso(getres_addr, clk as u64, data_addr);
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_GETPID);
            assert_eq!(regs.pt.x[0], 0);
            let res = read_timespec(&data, 0);
            assert_eq!(res.tv_sec, 0);
            assert_eq!(res.tv_nsec, expected_nsec);
        }
        {
            let (exit, regs) = call_vdso(getres_addr, CLOCK_MONOTONIC as u64, 0);
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_GETPID);
            assert_eq!(regs.pt.x[0], 0);
        }

        // 4. __kernel_gettimeofday combinations: (tv, tz), (tv, NULL), (NULL, tz), (NULL, NULL).
        {
            let tz_addr = data_addr + 32;
            unsafe {
                ((data.base + 32) as *mut [i32; 2]).write_volatile([42, 99]);
            }
            let h0_us = host.realtime_nanos() / 1_000;
            let (exit, regs) = call_vdso(gtod_addr, data_addr, tz_addr);
            let h1_us = host.realtime_nanos() / 1_000;
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_GETPID);
            assert_eq!(regs.pt.x[0], 0);

            let tv = read_timespec(&data, 0); // same 2x i64 layout as struct timeval
            assert!(tv.tv_sec > 1_500_000_000);
            assert!(tv.tv_nsec >= 0 && tv.tv_nsec < 1_000_000);
            let g_us = (tv.tv_sec as u64) * 1_000_000 + (tv.tv_nsec as u64);
            assert!(
                g_us >= h0_us.saturating_sub(10_000) && g_us <= h1_us.saturating_add(10_000),
                "gettimeofday {g_us} us vs host [{h0_us}, {h1_us}] us"
            );
            let tz = unsafe { ((data.base + 32) as *const [i32; 2]).read_volatile() };
            assert_eq!(tz, [0, 0]);

            // (tv, NULL) fills tv with zero traps and does not fault on NULL tz.
            let h0_us2 = host.realtime_nanos() / 1_000;
            let (exit_tv_only, regs_tv_only) = call_vdso(gtod_addr, data_addr, 0);
            let h1_us2 = host.realtime_nanos() / 1_000;
            assert_eq!(exit_tv_only, Exit::Syscall);
            assert_eq!(regs_tv_only.pt.x[8], SYS_GETPID);
            assert_eq!(regs_tv_only.pt.x[0], 0);
            let tv2 = read_timespec(&data, 0);
            let g_us2 = (tv2.tv_sec as u64) * 1_000_000 + (tv2.tv_nsec as u64);
            assert!(
                g_us2 >= h0_us2.saturating_sub(10_000) && g_us2 <= h1_us2.saturating_add(10_000)
            );

            // (NULL, tz) zeroes tz and returns 0.
            unsafe {
                ((data.base + 32) as *mut [i32; 2]).write_volatile([-7, 13]);
            }
            let (exit2, regs2) = call_vdso(gtod_addr, 0, tz_addr);
            assert_eq!(exit2, Exit::Syscall);
            assert_eq!(regs2.pt.x[8], SYS_GETPID);
            assert_eq!(regs2.pt.x[0], 0);
            let tz2 = unsafe { ((data.base + 32) as *const [i32; 2]).read_volatile() };
            assert_eq!(tz2, [0, 0]);

            // (NULL, NULL) returns 0 with zero traps and no fault.
            let (exit3, regs3) = call_vdso(gtod_addr, 0, 0);
            assert_eq!(exit3, Exit::Syscall);
            assert_eq!(regs3.pt.x[8], SYS_GETPID);
            assert_eq!(regs3.pt.x[0], 0);
        }

        // 5. Upper-32-bit garbage in `x0` (AAPCS64 C `int` argument only defines `w0`):
        //    both `__kernel_clock_gettime` and `__kernel_clock_getres` must handle it zero-trap!
        for &(dirty_x0, expected_res_ns) in &[
            (0xDEAD_BEEF_0000_0001u64, 1i64), // CLOCK_MONOTONIC with upper garbage
            (0xFFFF_FFFF_0000_0000u64, 1i64), // CLOCK_REALTIME with upper garbage
        ] {
            let (exit_gt, regs_gt) = call_vdso(gettime_addr, dirty_x0, data_addr);
            assert_eq!(exit_gt, Exit::Syscall);
            assert_eq!(
                regs_gt.pt.x[8], SYS_GETPID,
                "dirty upper-32 x0={dirty_x0:#x} must take vDSO fast path"
            );
            assert_eq!(regs_gt.pt.x[0], 0);
            assert!(read_timespec(&data, 0).is_valid());

            let (exit_gr, regs_gr) = call_vdso(getres_addr, dirty_x0, data_addr);
            assert_eq!(exit_gr, Exit::Syscall);
            assert_eq!(regs_gr.pt.x[8], SYS_GETPID);
            assert_eq!(regs_gr.pt.x[0], 0);
            let res = read_timespec(&data, 0);
            assert_eq!((res.tv_sec, res.tv_nsec), (0, expected_res_ns));
        }

        // 6. Unsupported / invalid clock IDs MUST fall back to SYS_CLOCK_GETTIME (113)
        //    and SYS_CLOCK_GETRES (114) with `x0` and `x1` intact.
        for &unsupported_clk in &[
            CLOCK_PROCESS_CPUTIME_ID as u32 as u64,
            CLOCK_MONOTONIC_RAW as u32 as u64,
            CLOCK_BOOTTIME as u32 as u64,
            (-1i32) as u32 as u64,
        ] {
            let (exit_gt, regs_gt) = call_vdso(gettime_addr, unsupported_clk, data_addr);
            assert_eq!(exit_gt, Exit::Syscall);
            assert_eq!(regs_gt.pt.x[8], SYS_CLOCK_GETTIME);
            assert_eq!(regs_gt.pt.x[0], unsupported_clk);
            assert_eq!(regs_gt.pt.x[1], data_addr);

            let (exit_gr, regs_gr) = call_vdso(getres_addr, unsupported_clk, data_addr);
            assert_eq!(exit_gr, Exit::Syscall);
            assert_eq!(regs_gr.pt.x[8], SYS_CLOCK_GETRES);
            assert_eq!(regs_gr.pt.x[0], unsupported_clk);
            assert_eq!(regs_gr.pt.x[1], data_addr);
        }

        // 7. NULL tp in `__kernel_clock_gettime` MUST fall back to SYS_CLOCK_GETTIME (113).
        {
            let (exit, regs) = call_vdso(gettime_addr, CLOCK_MONOTONIC as u64, 0);
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_CLOCK_GETTIME);
            assert_eq!(regs.pt.x[0], CLOCK_MONOTONIC as u64);
            assert_eq!(regs.pt.x[1], 0);
        }

        // 8. Live 128-bit `mul + umulh` hardware verification:
        //    Force a huge tick delta (`delta = 2^36` ticks) whose product `delta * mult`
        //    exceeds `u64::MAX`, exercising the high 64-bit `umulh` path on live ARM64
        //    silicon and verifying it matches `VvarData::monotonic_at`.
        {
            let freq = read_cntfrq_el0();
            let now_cnt = read_cntvct_el0();
            let huge_delta_base = now_cnt.saturating_sub(1u64 << 36);
            let snap = vdso
                .updater_mut()
                .calibrate(
                    1_000_000_000,
                    1_700_000_000_000_000_000,
                    huge_delta_base,
                    freq,
                )
                .expect("calibrate huge delta");
            let c_before = read_cntvct_el0();
            let (exit, regs) = call_vdso(gettime_addr, CLOCK_MONOTONIC as u64, data_addr);
            let c_after = read_cntvct_el0();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_GETPID);
            assert_eq!(regs.pt.x[0], 0);
            let ts = read_timespec(&data, 0);
            assert!(ts.is_valid());
            let guest_ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
            let expected_lo = snap.monotonic_at(c_before);
            let expected_hi = snap.monotonic_at(c_after);
            assert!(
                (expected_lo..=expected_hi).contains(&guest_ns),
                "128-bit mul+umulh mismatch: guest={guest_ns} not in [{expected_lo}, {expected_hi}]"
            );
        }

        // 9. Live AArch64 counter regression (`cntvct_base > CNTVCT_EL0`) + backward
        //    CLOCK_REALTIME step while CLOCK_MONOTONIC stays clamped:
        //    `subs; csel ..., lo` must clamp delta to 0 (preventing unsigned wraparound!)
        //    for BOTH `__kernel_clock_gettime` and `__kernel_gettimeofday`.
        {
            let freq = read_cntfrq_el0();
            let prev_clamp = vdso.updater().mono_clamp_ns();
            let future_cntvct = read_cntvct_el0().saturating_add(freq.saturating_mul(3600));
            let earlier_real_ns = 1_600_000_000_123_456_000u64;
            let snap = vdso
                .updater_mut()
                .calibrate(
                    prev_clamp.saturating_sub(50_000_000),
                    earlier_real_ns,
                    future_cntvct,
                    freq,
                )
                .expect("calibrate future cntvct_base");
            assert!(snap.mono_base_ns >= prev_clamp);
            assert_eq!(snap.real_base_ns, earlier_real_ns);

            let (exit_m, regs_m) = call_vdso(gettime_addr, CLOCK_MONOTONIC as u64, data_addr);
            assert_eq!(exit_m, Exit::Syscall);
            assert_eq!(regs_m.pt.x[8], SYS_GETPID);
            assert_eq!(regs_m.pt.x[0], 0);
            let ts_m = read_timespec(&data, 0);
            let mono_ns = (ts_m.tv_sec as u64) * 1_000_000_000 + (ts_m.tv_nsec as u64);
            assert_eq!(
                mono_ns, snap.mono_base_ns,
                "negative counter delta must clamp to 0 (no unsigned wrap)"
            );

            let (exit_g, regs_g) = call_vdso(gtod_addr, data_addr, 0);
            assert_eq!(exit_g, Exit::Syscall);
            assert_eq!(regs_g.pt.x[8], SYS_GETPID);
            assert_eq!(regs_g.pt.x[0], 0);
            let tv = read_timespec(&data, 0);
            assert_eq!(tv.tv_sec, (earlier_real_ns / 1_000_000_000) as i64);
            assert_eq!(
                tv.tv_nsec,
                ((earlier_real_ns % 1_000_000_000) / 1_000) as i64
            );

            // Restore live calibration for subsequent checks.
            vdso.updater_mut()
                .calibrate_from_host(&host)
                .expect("re-calibrate from host");
        }

        // 10. Seqlock-safe fallback mode (`set_fallback_required`) preserves clamp & clone_gen
        //     and causes both `__kernel_clock_gettime` and `__kernel_gettimeofday` to trap
        //     cleanly to SYS_CLOCK_GETTIME (113) and SYS_GETTIMEOFDAY (169).
        {
            let expected_clamp = vdso.updater().mono_clamp_ns();
            let expected_gen = vdso.updater_mut().bump_clone_generation();
            let fb_snap = vdso.updater_mut().set_fallback_required();
            assert_eq!(fb_snap.mult, 0);
            assert_eq!(fb_snap.shift, 0);
            assert_eq!(fb_snap.mono_clamp_ns, expected_clamp);
            assert_eq!(fb_snap.clone_generation, expected_gen);

            let (exit_gt, regs_gt) = call_vdso(gettime_addr, CLOCK_MONOTONIC as u64, data_addr);
            assert_eq!(exit_gt, Exit::Syscall);
            assert_eq!(regs_gt.pt.x[8], SYS_CLOCK_GETTIME);
            assert_eq!(regs_gt.pt.x[0], CLOCK_MONOTONIC as u64);
            assert_eq!(regs_gt.pt.x[1], data_addr);

            let (exit_gtod, regs_gtod) = call_vdso(gtod_addr, data_addr, data_addr + 32);
            assert_eq!(exit_gtod, Exit::Syscall);
            assert_eq!(regs_gtod.pt.x[8], SYS_GETTIMEOFDAY);
            assert_eq!(regs_gtod.pt.x[0], data_addr);
            assert_eq!(regs_gtod.pt.x[1], data_addr + 32);

            // Re-enable fast path via `calibrate_from_host`.
            vdso.updater_mut()
                .calibrate_from_host(&host)
                .expect("re-enable fast path");
        }

        // Release closure borrow on `vcpu` before direct `platform.run` calls below.
        let _ = call_vdso;

        // 11. Callee-saved GPRs (`x18..=x29`, `sp`) and FP/SIMD (`v0..=v31`, `fpsr`, `fpcr`)
        //     MUST be bit-for-bit preserved across BOTH vDSO fast paths and `svc #0` fallback.
        for &(fn_addr, x0, x1, expected_syscall) in &[
            (gettime_addr, CLOCK_MONOTONIC as u64, data_addr, SYS_GETPID),
            (getres_addr, CLOCK_MONOTONIC as u64, data_addr, SYS_GETPID),
            (gtod_addr, data_addr, data_addr + 32, SYS_GETPID),
            (
                gettime_addr,
                CLOCK_PROCESS_CPUTIME_ID as u64,
                data_addr,
                SYS_CLOCK_GETTIME,
            ),
        ] {
            let mut regs = Regs::default();
            regs.pt.pc = code_addr;
            regs.pt.sp = 0x0000_0000_0077_FFF0; // non-zero unmapped SP (proves stack-free!)
            regs.pt.x[0] = x0;
            regs.pt.x[1] = x1;
            regs.pt.x[18] = 0x1818_1818_1818_1818;
            regs.pt.x[19] = fn_addr;
            for (offset, slot) in regs.pt.x[20..=29].iter_mut().enumerate() {
                let r = (20 + offset) as u64;
                *slot = 0xAA00_0000_0000_0000u64 | (r * 0x0101_0101);
            }
            let mut expected_fp = FpState::default();
            for (i, slot) in expected_fp.vregs.iter_mut().enumerate() {
                *slot = [
                    0x1000_0000_0000_0001u64.wrapping_mul((i + 1) as u64),
                    0x2000_0000_0000_0003u64.wrapping_mul((i + 1) as u64),
                ];
            }
            expected_fp.fpsr = 0x0800_0010;
            expected_fp.fpcr = 0x01C0_0000;
            platform
                .set_fp_state(vcpu, &expected_fp.to_le_bytes())
                .expect("set_fp_state");
            let expected_saved_x = regs.pt.x;
            let expected_sp = regs.pt.sp;

            let exit = platform
                .run(vcpu, space, &mut regs)
                .expect("callee-saved run");
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], expected_syscall);
            assert_eq!(regs.pt.sp, expected_sp, "sp clobbered");
            for r in 18..=29usize {
                assert_eq!(
                    regs.pt.x[r], expected_saved_x[r],
                    "callee-saved register x{r} clobbered (fn={fn_addr:#x})"
                );
            }
            let mut actual_fp_bytes = [0u8; FpState::SIZE];
            platform
                .get_fp_state(vcpu, &mut actual_fp_bytes)
                .expect("get_fp_state");
            let actual_fp = FpState::from_le_bytes(&actual_fp_bytes);
            assert_eq!(actual_fp, expected_fp, "FP/SIMD state clobbered");
        }

        // 12. `__kernel_rt_sigreturn` MUST trigger Exit::Syscall with x8 == 139 (SYS_RT_SIGRETURN).
        {
            let mut regs = Regs::default();
            regs.pt.pc = sigret_addr;
            let exit = platform.run(vcpu, space, &mut regs).expect("sigret");
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_RT_SIGRETURN);
            assert_eq!(regs.pt.pc, sigret_addr + 8);
        }

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        vdso.release(&host).expect("release vdso");
        host.release_region(data.id).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    fn k5_arm64_live_concurrent_recalibration_and_clone_gen_stress() {
        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(503),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we release `vdso` after dropping `space`.
        let mut vdso =
            unsafe { install_arm64_vdso(&host, &platform, space) }.expect("install_arm64_vdso");
        let img = build_arm64_vdso_image();
        let gettime_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).unwrap();

        let code_addr = 0x0000_0000_0056_0000u64;
        let data_addr = 0x0000_0000_0057_0000u64;
        let code = map_code(&host, &platform, space, code_addr, &HARNESS_MONO_LOOP);
        let data = map_rw_data(&host, &platform, space, data_addr);

        let mut regs = Regs::default();
        regs.pt.pc = code_addr;
        regs.pt.x[19] = gettime_addr;
        regs.pt.x[20] = data_addr;
        regs.pt.x[21] = 200_000;
        regs.pt.x[22] = 0;
        regs.pt.x[23] = 0;
        regs.pt.x[24] = 1_000_000_000;

        let done = AtomicBool::new(false);
        let calibrations = AtomicU64::new(0);
        let bumps = AtomicU64::new(0);

        let exit = thread::scope(|s| {
            let updater = vdso.updater_mut();
            let host_ref = &host;
            let done_ref = &done;
            let cal_ref = &calibrations;
            let bump_ref = &bumps;

            let writer = s.spawn(move || {
                while !done_ref.load(Ordering::Relaxed) {
                    updater
                        .calibrate_from_host(host_ref)
                        .expect("concurrent calibrate");
                    let n = cal_ref.fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_multiple_of(4) {
                        updater.bump_clone_generation();
                        bump_ref.fetch_add(1, Ordering::Relaxed);
                    }
                    thread::yield_now();
                }
            });

            while calibrations.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            let res = platform.run(vcpu, space, &mut regs).expect("run");
            done.store(true, Ordering::Relaxed);
            writer.join().expect("writer thread joined");
            res
        });

        assert_eq!(exit, Exit::Syscall);
        assert_eq!(regs.pt.x[8], SYS_GETPID);
        assert_eq!(regs.pt.x[21], 0, "all 200,000 guest calls completed");
        assert_eq!(
            regs.pt.x[23], 0,
            "ZERO torn reads or backward jumps permitted under concurrent recalibration"
        );
        assert!(
            calibrations.load(Ordering::Relaxed) > 0,
            "concurrent writer must have performed recalibrations"
        );
        assert_eq!(
            vdso.updater().snapshot().clone_generation,
            bumps.load(Ordering::Relaxed)
        );

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        vdso.release(&host).expect("release vdso");
        host.release_region(data.id).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    #[ignore = "benchmark: head-to-head arm64 vDSO vs ptrace svc #0 vs native Linux clock_gettime"]
    fn bench_k5_arm64_vdso_vs_ptrace_vs_native() {
        unsafe extern "C" {
            fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
        }

        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(599),
                cpu_features: CpuFeatures::default(),
            })
            .expect("vcpu");

        // SAFETY: `host` outlives `vdso`, and we tear down via `vdso.release` after dropping `space`.
        let vdso =
            unsafe { install_arm64_vdso(&host, &platform, space) }.expect("install_arm64_vdso");
        let img = build_arm64_vdso_image();
        let gettime_addr =
            vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).unwrap();

        let vdso_code_addr = 0x0000_0000_0060_0000u64;
        let trap_code_addr = 0x0000_0000_0061_0000u64;
        let data_addr = 0x0000_0000_0062_0000u64;
        let vdso_code = map_code(
            &host,
            &platform,
            space,
            vdso_code_addr,
            &HARNESS_BENCH_VDSO_LOOP,
        );
        let trap_code = map_code(
            &host,
            &platform,
            space,
            trap_code_addr,
            &HARNESS_BENCH_TRAP_LOOP,
        );
        let data = map_rw_data(&host, &platform, space, data_addr);

        // Warm up runner thread & vDSO caches.
        {
            let mut regs = Regs::default();
            regs.pt.pc = vdso_code_addr;
            regs.pt.x[19] = gettime_addr;
            regs.pt.x[20] = data_addr;
            regs.pt.x[21] = 1_000;
            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        }

        // 1. Guest `__kernel_clock_gettime(CLOCK_MONOTONIC)` via arm64 vDSO (100,000 calls x 5 runs).
        const VDSO_CALLS: u64 = 100_000;
        const ROUNDS: usize = 5;
        let mut vdso_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let mut regs = Regs::default();
            regs.pt.pc = vdso_code_addr;
            regs.pt.x[19] = gettime_addr;
            regs.pt.x[20] = data_addr;
            regs.pt.x[21] = VDSO_CALLS;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut regs).expect("vdso run");
            let dt = t0.elapsed();
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(regs.pt.x[8], SYS_GETPID);
            assert_eq!(regs.pt.x[21], 0);
            vdso_ns_per_call.push(dt.as_nanos() as f64 / VDSO_CALLS as f64);
        }

        // 2. Guest trapping `svc #0` `SYS_CLOCK_GETTIME` inside PtracePlatform (2,000 calls).
        const TRAP_CALLS: usize = 2_000;
        let mut trap_samples_ns = Vec::with_capacity(TRAP_CALLS);
        let mut trap_regs = Regs::default();
        trap_regs.pt.pc = trap_code_addr;
        trap_regs.pt.x[1] = data_addr;
        for _ in 0..TRAP_CALLS {
            trap_regs.pt.x[0] = CLOCK_MONOTONIC as u64;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut trap_regs).expect("trap run");
            debug_assert_eq!(exit, Exit::Syscall);
            debug_assert_eq!(trap_regs.pt.x[8], SYS_CLOCK_GETTIME);
            debug_assert_eq!(trap_regs.pt.x[0], CLOCK_MONOTONIC as u64);
            let now_ns = host.monotonic_nanos();
            let ts = Timespec::from_nanos(now_ns);
            // SAFETY: `data.base` is mapped RW in the warden.
            unsafe {
                (data.base as *mut Timespec).write_volatile(ts);
            }
            trap_regs.pt.x[0] = 0;
            trap_samples_ns.push(t0.elapsed().as_nanos() as u64);
        }

        // 3. Native Linux `clock_gettime(CLOCK_MONOTONIC)` via libc/kernel vDSO (100,000 calls x 5 runs).
        const NATIVE_CALLS: usize = 100_000;
        let mut native_vdso_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let mut ts = Timespec::default();
            let t0 = Instant::now();
            for _ in 0..NATIVE_CALLS {
                // SAFETY: `&mut ts` is a valid aligned `Timespec`.
                let rc = unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
                std::hint::black_box(rc);
                std::hint::black_box(&ts);
            }
            let dt = t0.elapsed();
            native_vdso_ns_per_call.push(dt.as_nanos() as f64 / NATIVE_CALLS as f64);
        }

        // 4. Native Linux raw `SYS_clock_gettime` syscall via `LinuxHost::monotonic_nanos` (100,000 calls x 5 runs).
        let mut native_syscall_ns_per_call = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let t0 = Instant::now();
            for _ in 0..NATIVE_CALLS {
                let ns = host.monotonic_nanos();
                std::hint::black_box(ns);
            }
            let dt = t0.elapsed();
            native_syscall_ns_per_call.push(dt.as_nanos() as f64 / NATIVE_CALLS as f64);
        }

        let summary_f64 = |mut v: Vec<f64>| -> (f64, f64, f64) {
            v.sort_by(|a, b| a.total_cmp(b));
            let avg = v.iter().sum::<f64>() / v.len() as f64;
            (avg, v[0], v[v.len() - 1])
        };

        let (vdso_avg, vdso_min, vdso_max) = summary_f64(vdso_ns_per_call);
        let (nat_v_avg, nat_v_min, nat_v_max) = summary_f64(native_vdso_ns_per_call);
        let (nat_s_avg, nat_s_min, nat_s_max) = summary_f64(native_syscall_ns_per_call);

        trap_samples_ns.sort_unstable();
        let trap_avg_ns = trap_samples_ns.iter().sum::<u64>() as f64 / trap_samples_ns.len() as f64;
        let trap_p50_ns = trap_samples_ns[trap_samples_ns.len() / 2] as f64;
        let trap_p95_ns = trap_samples_ns[(trap_samples_ns.len() * 95) / 100] as f64;

        let speedup_vs_ptrace = trap_avg_ns / vdso_avg;
        let cntfrq = read_cntfrq_el0();

        println!("=== K5 arm64 Linux vDSO Head-to-Head Benchmark (CNTFRQ_EL0={cntfrq} Hz) ===");
        println!(
            "Guest rvisor arm64 vDSO (100,000 calls x {ROUNDS}, 0 traps): avg={vdso_avg:.2} ns/call (min={vdso_min:.2}, max={vdso_max:.2})"
        );
        println!(
            "Guest ptrace svc #0 trap (2,000 calls):                    avg={:.2} us/call ({trap_avg_ns:.0} ns, p50={:.2} us, p95={:.2} us)",
            trap_avg_ns / 1_000.0,
            trap_p50_ns / 1_000.0,
            trap_p95_ns / 1_000.0
        );
        println!(
            "Native Linux clock_gettime (libc/vDSO, 100,000 x {ROUNDS}): avg={nat_v_avg:.2} ns/call (min={nat_v_min:.2}, max={nat_v_max:.2})"
        );
        println!(
            "Native Linux clock_gettime (raw svc #0, 100,000 x {ROUNDS}): avg={nat_s_avg:.2} ns/call (min={nat_s_min:.2}, max={nat_s_max:.2})"
        );
        println!("Speedup (rvisor arm64 vDSO vs ptrace svc #0): {speedup_vs_ptrace:.1}x");

        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        vdso.release(&host).expect("release vdso");
        host.release_region(data.id).unwrap();
        host.release_region(trap_code.id).unwrap();
        host.release_region(vdso_code.id).unwrap();
    }
}
