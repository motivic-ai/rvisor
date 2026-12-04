use super::*;

fn bv(image: &[u8]) -> u64 {
    read_u64(image, XSAVE_XSTATE_BV_OFFSET)
}

#[test]
fn host_layout_is_sane() {
    let h = HostXsave::get();
    assert_eq!(h.user_mask & XFEATURE_MASK_FPSSE, XFEATURE_MASK_FPSSE);
    assert_eq!(h.guest_mask & !XFEATURE_MASK_VECTOR, 0);
    let mut end = XSTATE_MIN_SIZE;
    for c in &h.components {
        assert!(c.offset >= end, "components do not overlap");
        end = c.offset + c.len;
    }
    assert_eq!(end.max(XSTATE_MIN_SIZE), h.size);
}

#[test]
fn guest_ranges_cover_exactly_the_guest_registers() {
    let h = HostXsave::get();
    let mut covered = vec![false; h.size];
    for [off, len] in h.guest_ranges() {
        for b in &mut covered[off as usize..(off + len) as usize] {
            assert!(!*b, "ranges overlap");
            *b = true;
        }
    }
    assert!(covered[..FXSAVE_REGS_SIZE].iter().all(|&b| b));
    assert!(
        !covered[FXSAVE_REGS_SIZE..XSTATE_MIN_SIZE.min(h.size)]
            .iter()
            .any(|&b| b)
    );
    for c in &h.components {
        let want = h.guest_mask & c.bit != 0;
        assert!(
            covered[c.offset..c.offset + c.len]
                .iter()
                .all(|&b| b == want)
        );
    }
}

#[test]
fn a_cap_drops_the_components_that_do_not_fit() {
    let h = HostXsave::get();
    let capped = HostXsave::detect(XSTATE_MIN_SIZE);
    assert_eq!(capped.size, h.size.min(XSTATE_MIN_SIZE));
    assert_eq!(capped.user_mask, h.user_mask & XFEATURE_MASK_FPSSE);
    assert!(capped.components.is_empty());
}

#[test]
fn filter_drops_what_the_mask_or_xstate_bv_does_not_name() {
    let h = HostXsave::get();
    if !h.has_header() {
        return;
    }
    let mut src = vec![0xa5u8; h.size];
    src[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
        .copy_from_slice(&u64::MAX.to_le_bytes());
    let mut out = vec![0xffu8; h.size];
    h.filter(&src, h.guest_mask, &mut out);
    assert_eq!(bv(&out), h.guest_mask);
    assert_eq!(read_u32(&out, MXCSR_OFFSET), 0xa5a5_a5a5 & h.mxcsr_mask);
    assert!(
        out[FXSAVE_REGS_SIZE..XSAVE_XSTATE_BV_OFFSET]
            .iter()
            .all(|&b| b == 0)
    );
    assert!(
        out[XSAVE_XSTATE_BV_OFFSET + 8..XSTATE_MIN_SIZE]
            .iter()
            .all(|&b| b == 0)
    );
    for c in &h.components {
        let want = if h.guest_mask & c.bit != 0 { 0xa5 } else { 0 };
        assert!(out[c.offset..c.offset + c.len].iter().all(|&b| b == want));
    }

    // A component whose bit is clear comes out initial, whatever its bytes were.
    src[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8].fill(0);
    h.filter(&src, h.user_mask, &mut out);
    let mut init = h.init_image();
    assert_eq!(&init[..2], &FpState::DEFAULT_FCW.to_le_bytes());
    assert_eq!(read_u32(&init, MXCSR_OFFSET), FpState::DEFAULT_MXCSR);
    init[MXCSR_OFFSET..MXCSR_OFFSET + 4]
        .copy_from_slice(&(0xa5a5_a5a5 & h.mxcsr_mask).to_le_bytes());
    assert_eq!(out, init);
}

#[test]
fn keep_host_components_never_takes_a_guest_bit_from_the_host_or_a_host_bit_from_the_guest() {
    let h = HostXsave::get();
    if !h.has_header() {
        return;
    }
    let mut host = vec![0x11u8; h.size];
    host[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
        .copy_from_slice(&u64::MAX.to_le_bytes());
    let mut image = vec![0x22u8; h.size];
    image[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
        .copy_from_slice(&u64::MAX.to_le_bytes());
    h.keep_host_components(&host, &mut image);
    assert_eq!(bv(&image), h.user_mask);
    for c in &h.components {
        let want = if h.guest_mask & c.bit != 0 {
            0x22
        } else {
            0x11
        };
        assert!(image[c.offset..c.offset + c.len].iter().all(|&b| b == want));
    }
}

#[test]
fn keep_host_components_is_noop_on_fxsave_only() {
    let fx = HostXsave::fxsave_only();
    assert!(!fx.has_header());
    assert_eq!(fx.size, FpState::FXSAVE_SIZE);
    let host = vec![0x11u8; fx.size];
    let mut image = vec![0x22u8; fx.size];
    fx.keep_host_components(&host, &mut image);
    assert!(image.iter().all(|&b| b == 0x22));
}

#[test]
fn with_mask_enforces_xcr0_dependencies_and_fxsave_only() {
    let fx = HostXsave::fxsave_only();
    assert!(!fx.has_header());
    assert_eq!(fx.size, FpState::FXSAVE_SIZE);
    assert_eq!(fx.layout(), FXSAVE_FP_LAYOUT);

    let h = HostXsave::get();
    if !h.has_header() {
        return;
    }
    // Partial AVX-512 bits (opmask only) or AVX-512 without YMM must strip all of 0xe0.
    let partial = HostXsave::with_mask(
        XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_OPMASK,
        4096,
    );
    assert_eq!(partial.user_mask & XFEATURE_MASK_AVX512, 0);
    let no_ymm = HostXsave::with_mask(XFEATURE_MASK_FPSSE | XFEATURE_MASK_AVX512, 4096);
    assert_eq!(no_ymm.user_mask, XFEATURE_MASK_FPSSE);
    assert_eq!(no_ymm.size, XSTATE_MIN_SIZE);
}
