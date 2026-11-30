//! Guest vDSO (`linux-vdso.so.1`) and seqlock-protected `vvar` data page.
//!
//! Architecture-specific vDSO ELF64 builders and hardware counter helpers live
//! beside one another (`arm64.rs` and `x86_64.rs`).
//!
//! ## Rule H2 Fixed Layout Inside `AddressSpaceLayout::vdso_reserved`
//!
//! Within `vdso_reserved` (`[0x7eff_ffff_0000, 0x7f00_0000_0000)` on arm64 and x86-64 — 16 × 4 KiB pages):
//! - **Page 0 (`+0x0000`):** `sigreturn_trampoline_page` (RX, untouched — preserves Rule H2
//!   invariant for saved signal frames pointing to `sigreturn_trampoline_addr`).
//! - **Page 1 (`+0x1000`):** unmapped guard page separating the signal-return trampoline from
//!   `vvar` (rejected by [`crate::ptrace::validate_guest_range`]).
//! - **Page 2 (`+0x2000`):** `vvar` data page (RO to guest, RW to warden via [`PooledVvar`] pool extents).
//! - **Page 3 (`+0x3000`):** `vdso` ELF64 `ET_DYN` code page (`AT_SYSINFO_EHDR`, RX to guest).
//!   Located at `vvar + page_size` so position-independent guest code reaches `vvar` via a
//!   fixed `-4096` page-relative offset (`adrp x9, -4096` on arm64, RIP-relative `lea r9, ...` on x86-64).
//! - **Pages 4..15 (`+0x4000..+0x1_0000`):** unmapped reserved room for future growth.
//!
//! ## Seqlock Consistency Protocol
//!
//! [`VvarData`] is a single 64-byte cache-line-aligned `#[repr(C)]` record at offset `0` of
//! the `vvar` page. The warden is the sole writer (via [`VvarUpdater`]) and updates payload
//! fields under an even/odd seqlock (`seq`):
//!
//! 1. Increment `seq` to odd (`Relaxed`), followed by `fence(Ordering::SeqCst)` (which also
//!    orders the odd store before the `publish_counter` read in `calibrate_inner` and
//!    `fall_back_with`).
//! 2. Store payload fields (`Relaxed` atomics).
//! 3. Store `seq + 2` (even) with `Ordering::Release`.
//!
//! Readers (guest vDSO machine code or [`read_vvar_consistent`]) load `seq` with `Acquire`
//! (`ldar` on arm64, TSO load + `lfence` on x86-64), retry while odd, read the counter and
//! payload fields, issue a load barrier (`dmb ishld` / `lfence` / `fence(Ordering::Acquire)`),
//! and re-read `seq`, retrying if it changed.

pub mod arm64;
pub mod x86_64;

use core::cell::UnsafeCell;
use core::mem::{align_of, offset_of, size_of};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use std::sync::Arc;

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, ET_DYN, EV_CURRENT, PT_DYNAMIC, PT_LOAD,
};
use rvisor_kernel_arch::AddressSpaceLayout;
use rvisor_kernel_core::{HostError, HostRegion, PlatformError};
use rvisor_kernel_frames::{ExtentPool, ExtentSlice, FrameError};

/// Size in bytes of both the `vvar` data page and the single-page ELF64 vDSO image.
pub const VDSO_PAGE_SIZE: usize = 4096;

/// Page index of `vvar` relative to `layout.sigreturn_trampoline_page` inside `vdso_reserved`.
///
/// Page 0 is the signal-return trampoline and Page 1 is an unmapped guard page.
pub const VDSO_VVAR_PAGE_OFFSET: u64 = 2;

/// Page index of the vDSO ELF64 image relative to `layout.sigreturn_trampoline_page`.
///
/// Always sits immediately after `vvar` (`vdso - vvar == page_size`).
pub const VDSO_CODE_PAGE_OFFSET: u64 = 3;

/// Largest deviation from the measured counter frequency that
/// [`VvarUpdater::recalibrate_tracking`] publishes (Linux NTP's `MAXFREQ`).
pub const TRACKING_MAX_PPM: u128 = 500;

/// A counter whose rate, measured over the whole run, is this far (ppm) from nominal is
/// not usable as a clock: [`VvarUpdater::recalibrate_tracking`] drops to syscall fallback.
pub const TRACKING_MAX_NOMINAL_ERROR_PPM: u128 = 10_000;

/// Shortest baseline (ns) over which the measured counter rate replaces the nominal one.
const TRACKING_MIN_BASELINE_NS: u64 = 1_000_000_000;

/// Shortest interval (ns) over which [`VvarUpdater::recalibrate_tracking`] measures the
/// counter rate. A calibration sooner than this after the last sample (after a snapshot,
/// or leaving fallback) publishes the last measured rate and keeps the older sample, so
/// one sample's error is never divided by a short interval.
pub const TRACKING_MIN_INTERVAL_NS: u64 = 500_000_000;

/// Tries per calibration at bracketing the sampled clocks between two counter reads.
pub const SAMPLE_TRIES: usize = 5;

/// A bracket at most this wide (ns of counter) is used without further tries.
pub const SAMPLE_GOOD_NS: u64 = 2_000;

/// When the narrowest bracket of a calibration is wider than this (ns of counter), the
/// calibration is skipped: the bracket's midpoint can be off by half its width.
pub const SAMPLE_MAX_NS: u64 = 20_000;

/// Compute the fixed guest virtual address of the `vvar` page for `layout`,
/// returning `None` if `layout.vdso_reserved` is too small to contain it.
pub const fn vvar_page_for_layout(layout: &AddressSpaceLayout) -> Option<u64> {
    let Some(offset) = layout.page_size.checked_mul(VDSO_VVAR_PAGE_OFFSET) else {
        return None;
    };
    let Some(addr) = layout.sigreturn_trampoline_page.checked_add(offset) else {
        return None;
    };
    if layout.vdso_reserved.contains_range(addr, layout.page_size) {
        Some(addr)
    } else {
        None
    }
}

/// Compute the fixed guest virtual address of the vDSO ELF64 page (`AT_SYSINFO_EHDR`)
/// for `layout`, returning `None` if `layout.vdso_reserved` is too small to contain it.
pub const fn vdso_page_for_layout(layout: &AddressSpaceLayout) -> Option<u64> {
    let Some(offset) = layout.page_size.checked_mul(VDSO_CODE_PAGE_OFFSET) else {
        return None;
    };
    let Some(addr) = layout.sigreturn_trampoline_page.checked_add(offset) else {
        return None;
    };
    if layout.vdso_reserved.contains_range(addr, layout.page_size) {
        Some(addr)
    } else {
        None
    }
}

/// `(vvar_va, vdso_va, image)` of the vDSO a warden maps into guests on this host,
/// or `None` where none is wired (yet).
pub fn guest_vdso_for_host() -> Option<(u64, u64, [u8; VDSO_PAGE_SIZE])> {
    if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some((
            arm64::ARM64_VVAR_PAGE,
            arm64::ARM64_VDSO_PAGE,
            arm64::build_arm64_vdso_image(),
        ))
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some((
            x86_64::X86_64_VVAR_PAGE,
            x86_64::X86_64_VDSO_PAGE,
            x86_64::build_x86_64_vdso_image(),
        ))
    } else {
        None
    }
}

/// Error returned by [`VvarUpdater`] construction or calibration.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VvarError {
    /// Counter frequency was zero (or outside representable `(mult, shift)` bounds).
    InvalidFrequency,
    /// Provided `vvar` base pointer was null.
    NullBase,
    /// Provided `vvar` base pointer was not 64-byte aligned.
    UnalignedBase,
    /// Backing [`HostRegion`] was smaller than [`VDSO_PAGE_SIZE`].
    RegionTooSmall,
    /// Existing `vvar` seqlock was odd (write-in-progress or corrupted).
    InconsistentSeqlock,
}

impl core::fmt::Display for VvarError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidFrequency => write!(f, "invalid vvar counter frequency"),
            Self::NullBase => write!(f, "null vvar base pointer"),
            Self::UnalignedBase => write!(f, "vvar base pointer is not 64-byte aligned"),
            Self::RegionTooSmall => write!(f, "vvar host region is smaller than 4096 bytes"),
            Self::InconsistentSeqlock => write!(f, "existing vvar seqlock is odd"),
        }
    }
}

impl std::error::Error for VvarError {}

/// Error returned when installing a guest vDSO and `vvar` page into an address space.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VdsoInstallError {
    Host(HostError),
    Platform(PlatformError),
    Vvar(VvarError),
    Frame(FrameError),
}

impl From<FrameError> for VdsoInstallError {
    fn from(e: FrameError) -> Self {
        Self::Frame(e)
    }
}

impl From<HostError> for VdsoInstallError {
    fn from(e: HostError) -> Self {
        Self::Host(e)
    }
}

impl From<PlatformError> for VdsoInstallError {
    fn from(e: PlatformError) -> Self {
        Self::Platform(e)
    }
}

impl From<VvarError> for VdsoInstallError {
    fn from(e: VvarError) -> Self {
        Self::Vvar(e)
    }
}

impl core::fmt::Display for VdsoInstallError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Host(e) => write!(f, "vdso host error: {e:?}"),
            Self::Platform(e) => write!(f, "vdso platform error: {e:?}"),
            Self::Vvar(e) => write!(f, "vdso vvar error: {e}"),
            Self::Frame(e) => write!(f, "vdso extent error: {e:?}"),
        }
    }
}

impl std::error::Error for VdsoInstallError {}

/// Shared, zero-padding `vvar` data block mapped read-only into guests at `vvar` offset `0`.
///
/// Shared across `arm64` and future `x86_64` vDSOs so calibration, monotonic clamping,
/// clone generation tracking, and cross-platform tests share one ABI.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C, align(64))]
pub struct VvarData {
    /// Seqlock sequence counter: even = consistent snapshot, odd = write in progress.
    pub seq: u32,
    /// Explicit padding to keep all 64-bit fields naturally aligned with zero implicit padding.
    pub _pad0: u32,
    /// Counter reading (`CNTVCT_EL0` on arm64) at last calibration.
    pub cntvct_base: u64,
    /// Clamped `CLOCK_MONOTONIC` nanoseconds at `cntvct_base`.
    pub mono_base_ns: u64,
    /// `CLOCK_REALTIME` nanoseconds at `cntvct_base`.
    pub real_base_ns: u64,
    /// Fixed-point multiplier for `((delta_ticks as u128 * mult as u128) >> shift) as u64`.
    pub mult: u32,
    /// Fixed-point right-shift exponent (`1 <= shift <= 63`).
    pub shift: u32,
    /// Counter frequency in Hz (`CNTFRQ_EL0` on arm64).
    pub cntfrq_hz: u64,
    /// Monotonic sandbox clone/restore generation counter (for guest RNG reseeding / epoch).
    pub clone_generation: u64,
    /// Highest monotonic timestamp (ns) ever guaranteed published by calibration.
    pub mono_clamp_ns: u64,
}

/// Verified byte offsets inside [`VvarData`] shared with architecture-specific vDSO machine code.
pub const VVAR_OFF_SEQ: usize = offset_of!(VvarData, seq);
pub const VVAR_OFF_CNTVCT_BASE: usize = offset_of!(VvarData, cntvct_base);
pub const VVAR_OFF_MONO_BASE_NS: usize = offset_of!(VvarData, mono_base_ns);
pub const VVAR_OFF_REAL_BASE_NS: usize = offset_of!(VvarData, real_base_ns);
pub const VVAR_OFF_MULT: usize = offset_of!(VvarData, mult);
pub const VVAR_OFF_SHIFT: usize = offset_of!(VvarData, shift);
pub const VVAR_OFF_CNTFRQ_HZ: usize = offset_of!(VvarData, cntfrq_hz);
pub const VVAR_OFF_CLONE_GEN: usize = offset_of!(VvarData, clone_generation);
pub const VVAR_OFF_MONO_CLAMP_NS: usize = offset_of!(VvarData, mono_clamp_ns);

impl VvarData {
    /// Returns `true` if `mult`, `shift`, and `cntfrq_hz` hold a valid calibration.
    #[inline]
    pub const fn is_calibrated(&self) -> bool {
        self.mult != 0 && self.shift >= 1 && self.shift <= 63 && self.cntfrq_hz != 0
    }

    /// Compute `CLOCK_MONOTONIC` nanoseconds at `raw_counter` using the saturating-delta
    /// fixed-point formula mirrored by the guest vDSO.
    ///
    /// Note: this Rust helper saturates at `u64::MAX`, whereas the AArch64 vDSO uses
    /// 64-bit wrapping `add` (identical for all timestamps up to `u64::MAX` ns, i.e.
    /// ~584 years of monotonic uptime / Unix epoch year 2554).
    #[inline]
    pub const fn monotonic_at(&self, raw_counter: u64) -> u64 {
        let delta = raw_counter.saturating_sub(self.cntvct_base);
        self.mono_base_ns
            .saturating_add(ticks_to_nanos(delta, self.mult, self.shift))
    }

    /// Compute `CLOCK_REALTIME` nanoseconds at `raw_counter` using the saturating-delta
    /// fixed-point formula mirrored by the guest vDSO.
    ///
    /// Note: this Rust helper saturates at `u64::MAX`, whereas the AArch64 vDSO uses
    /// 64-bit wrapping `add` (identical for all Unix timestamps prior to year 2554).
    #[inline]
    pub const fn realtime_at(&self, raw_counter: u64) -> u64 {
        let delta = raw_counter.saturating_sub(self.cntvct_base);
        self.real_base_ns
            .saturating_add(ticks_to_nanos(delta, self.mult, self.shift))
    }
}

/// Atomic in-place representation of [`VvarData`] for race-free concurrent seqlock
/// reads and writes in Rust and guest code.
#[repr(C, align(64))]
struct VvarAtomic {
    seq: AtomicU32,
    _pad0: AtomicU32,
    cntvct_base: AtomicU64,
    mono_base_ns: AtomicU64,
    real_base_ns: AtomicU64,
    mult: AtomicU32,
    shift: AtomicU32,
    cntfrq_hz: AtomicU64,
    clone_generation: AtomicU64,
    mono_clamp_ns: AtomicU64,
}

const _: () = {
    assert!(size_of::<VvarData>() == 64);
    assert!(align_of::<VvarData>() == 64);
    assert!(VVAR_OFF_SEQ == 0x00);
    assert!(VVAR_OFF_CNTVCT_BASE == 0x08);
    assert!(VVAR_OFF_MONO_BASE_NS == 0x10);
    assert!(VVAR_OFF_REAL_BASE_NS == 0x18);
    assert!(VVAR_OFF_MULT == 0x20);
    assert!(VVAR_OFF_SHIFT == 0x24);
    assert!(VVAR_OFF_CNTFRQ_HZ == 0x28);
    assert!(VVAR_OFF_CLONE_GEN == 0x30);
    assert!(VVAR_OFF_MONO_CLAMP_NS == 0x38);

    assert!(size_of::<VvarAtomic>() == size_of::<VvarData>());
    assert!(align_of::<VvarAtomic>() == align_of::<VvarData>());
    assert!(offset_of!(VvarAtomic, seq) == VVAR_OFF_SEQ);
    assert!(offset_of!(VvarAtomic, cntvct_base) == VVAR_OFF_CNTVCT_BASE);
    assert!(offset_of!(VvarAtomic, mono_base_ns) == VVAR_OFF_MONO_BASE_NS);
    assert!(offset_of!(VvarAtomic, real_base_ns) == VVAR_OFF_REAL_BASE_NS);
    assert!(offset_of!(VvarAtomic, mult) == VVAR_OFF_MULT);
    assert!(offset_of!(VvarAtomic, shift) == VVAR_OFF_SHIFT);
    assert!(offset_of!(VvarAtomic, cntfrq_hz) == VVAR_OFF_CNTFRQ_HZ);
    assert!(offset_of!(VvarAtomic, clone_generation) == VVAR_OFF_CLONE_GEN);
    assert!(offset_of!(VvarAtomic, mono_clamp_ns) == VVAR_OFF_MONO_CLAMP_NS);
};

impl VvarAtomic {
    fn try_read_consistent(&self) -> Option<VvarData> {
        let s1 = self.seq.load(Ordering::Acquire);
        if (s1 & 1) != 0 {
            return None;
        }
        let cntvct_base = self.cntvct_base.load(Ordering::Relaxed);
        let mono_base_ns = self.mono_base_ns.load(Ordering::Relaxed);
        let real_base_ns = self.real_base_ns.load(Ordering::Relaxed);
        let mult = self.mult.load(Ordering::Relaxed);
        let shift = self.shift.load(Ordering::Relaxed);
        let cntfrq_hz = self.cntfrq_hz.load(Ordering::Relaxed);
        let clone_generation = self.clone_generation.load(Ordering::Relaxed);
        let mono_clamp_ns = self.mono_clamp_ns.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let s2 = self.seq.load(Ordering::Relaxed);
        if s1 == s2 {
            Some(VvarData {
                seq: s1,
                _pad0: 0,
                cntvct_base,
                mono_base_ns,
                real_base_ns,
                mult,
                shift,
                cntfrq_hz,
                clone_generation,
                mono_clamp_ns,
            })
        } else {
            None
        }
    }

    fn read_consistent(&self) -> VvarData {
        loop {
            if let Some(snap) = self.try_read_consistent() {
                return snap;
            }
            core::hint::spin_loop();
        }
    }
}

/// Compute optimal fixed-point `(mult, shift)` converting counter ticks at `freq_hz`
/// into nanoseconds via `((delta_ticks as u128 * mult as u128) >> shift) as u64`.
///
/// Chooses the largest `shift` in `1..=63` such that the nearest-rounded multiplier
/// `round((1_000_000_000 << shift) / freq_hz)` fits in `u32` (`1..=u32::MAX`).
/// Because `1 <= shift <= 63`, both `shift` and `64 - shift` are strictly in `1..=63`,
/// avoiding edge cases in 128-bit `mul` + `umulh` + variable-shift sequences.
///
/// Returns `None` iff `freq_hz == 0`.
pub const fn compute_mult_shift(freq_hz: u64) -> Option<(u32, u32)> {
    if freq_hz == 0 {
        return None;
    }
    let freq = freq_hz as u128;
    let mut shift = 63u32;
    while shift >= 1 {
        let num = (1_000_000_000u128 << shift) + (freq / 2);
        let mult = num / freq;
        if mult > 0 && mult <= u32::MAX as u128 {
            return Some((mult as u32, shift));
        }
        shift -= 1;
    }
    None
}

/// Convert `delta_ticks` to nanoseconds using fixed-point `(mult, shift)`,
/// saturating at `u64::MAX` if `(delta_ticks as u128 * mult as u128) >> shift`
/// exceeds `u64::MAX`.
#[inline]
pub const fn ticks_to_nanos(delta_ticks: u64, mult: u32, shift: u32) -> u64 {
    if shift == 0 || shift >= 64 {
        return 0;
    }
    let prod = (delta_ticks as u128) * (mult as u128);
    let shifted = prod >> shift;
    if shifted > u64::MAX as u128 {
        u64::MAX
    } else {
        shifted as u64
    }
}

/// Convert `delta_ticks` to nanoseconds, rounding UP on any non-zero fractional remainder
/// and saturating at `u64::MAX` on overflow.
///
/// Used by [`VvarUpdater::calibrate`] and [`VvarUpdater::freeze_for_snapshot`] when computing
/// the monotonic clamping floor so that splitting a tick interval at recalibration
/// (`floor(a) + floor(b)`) can never dip 1 ns below the unsplit extrapolation
/// (`floor(a + b)`): `ceil(a) + floor(b) >= floor(a + b)` holds identically for all `a, b >= 0`.
///
/// **Recalibration cadence note:** On non-integer-ns frequencies (such as 24 MHz Apple Silicon,
/// where 1 tick = `41.666...` ns), each recalibration whose `delta` has a non-zero fractional
/// remainder can ratchet `mono_clamp_ns` forward by at most `+1 ns` relative to true floor.
/// At a normal warden recalibration cadence (e.g. `<= 1 Hz` NTP/drift sync), this adds at most
/// `1 ppb` (well below oscillator drift); production wardens should not recalibrate in a
/// high-frequency tight loop.
#[inline]
pub const fn ticks_to_nanos_ceil(delta_ticks: u64, mult: u32, shift: u32) -> u64 {
    if shift == 0 || shift >= 64 {
        return 0;
    }
    let prod = (delta_ticks as u128) * (mult as u128);
    let mask = (1u128 << shift) - 1;
    let shifted = prod >> shift;
    if shifted > u64::MAX as u128 {
        return u64::MAX;
    }
    let floor = shifted as u64;
    if (prod & mask) != 0 {
        floor.saturating_add(1)
    } else {
        floor
    }
}

/// Read a consistent [`VvarData`] snapshot from `vvar_base` using the seqlock protocol.
///
/// # Safety
/// `vvar_base` must point to a valid, readable, 64-byte-aligned [`VvarData`] allocation
/// that remains mapped for the duration of this call.
pub unsafe fn read_vvar_consistent(vvar_base: *const VvarData) -> VvarData {
    // SAFETY: `VvarAtomic` has identical size, alignment, and field offsets to `VvarData`.
    let slot = unsafe { &*vvar_base.cast::<VvarAtomic>() };
    slot.read_consistent()
}

/// Perform a single non-blocking seqlock read attempt on `vvar_base`.
///
/// Returns `None` if a write is currently in progress (`seq` is odd) or if `seq`
/// changed during the read. Useful for deterministic torn-read testing.
///
/// # Safety
/// `vvar_base` must point to a valid, readable, 64-byte-aligned [`VvarData`] allocation
/// that remains mapped for the duration of this call.
pub unsafe fn try_read_vvar_consistent(vvar_base: *const VvarData) -> Option<VvarData> {
    // SAFETY: `VvarAtomic` has identical size, alignment, and field offsets to `VvarData`.
    let slot = unsafe { &*vvar_base.cast::<VvarAtomic>() };
    slot.try_read_consistent()
}

/// Result of [`VvarUpdater::tracking_freq`].
struct Tracking {
    freq_hz: u64,
    measured_rate: Option<u128>,
    new_sample: bool,
}

/// Sample `(mono_ns, real_ns)` between two counter reads up to [`SAMPLE_TRIES`] times,
/// stopping early once a bracket is at most [`SAMPLE_GOOD_NS`] wide (in counter time at
/// `freq_hz`), and returning the narrowest bracket `(midpoint, mono_ns, real_ns)` if its
/// width is at most [`SAMPLE_MAX_NS`], or `None` when every try exceeded [`SAMPLE_MAX_NS`].
#[cfg_attr(
    not(any(
        test,
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )),
    allow(dead_code)
)]
fn sample_clocks_bracketed(
    freq_hz: u64,
    mut read_counter: impl FnMut() -> u64,
    mut clocks: impl FnMut() -> (u64, u64),
) -> Option<(u64, u64, u64)> {
    if freq_hz == 0 {
        return None;
    }
    let ns_to_ticks = |ns: u64| -> u64 {
        let ticks = (u128::from(ns) * u128::from(freq_hz)).div_ceil(1_000_000_000);
        u64::try_from(ticks).unwrap_or(u64::MAX).max(1)
    };
    let good_ticks = ns_to_ticks(SAMPLE_GOOD_NS);
    let max_ticks = ns_to_ticks(SAMPLE_MAX_NS);
    let mut best: Option<(u64, u64, u64, u64)> = None;
    for _ in 0..SAMPLE_TRIES {
        let c0 = read_counter();
        let (mono_ns, real_ns) = clocks();
        let c1 = read_counter();
        let width = c1.wrapping_sub(c0);
        let mid = c0.wrapping_add(width / 2);
        if width <= good_ticks {
            return Some((mid, mono_ns, real_ns));
        }
        if best.is_none_or(|b| width < b.0) {
            best = Some((width, mid, mono_ns, real_ns));
        }
    }
    best.filter(|b| b.0 <= max_ticks)
        .map(|(_, mid, mono, real)| (mid, mono, real))
}

/// Warden-side single-writer updater for a live `vvar` data page.
///
/// Enforces the seqlock write protocol (`seq` odd -> `SeqCst` fence -> payload writes ->
/// `Release` store `seq` even) and monotonic clamping so guest `CLOCK_MONOTONIC` never
/// steps backward across recalibrations or snapshot restores.
pub struct VvarUpdater {
    ptr: NonNull<VvarAtomic>,
    calibrated: bool,
    last_cntvct_base: u64,
    last_mono_base_ns: u64,
    last_real_base_ns: u64,
    last_mult: u32,
    last_shift: u32,
    last_cntfrq_hz: u64,
    last_mono_clamp_ns: u64,
    clone_generation: u64,
    /// `(counter, caller monotonic ns)` at the last [`Self::recalibrate_tracking`].
    last_sample: Option<(u64, u64)>,
    /// `(counter, caller monotonic ns)` at the first [`Self::recalibrate_tracking`].
    rate_origin: Option<(u64, u64)>,
    /// Counter rate (Hz) measured over the last interval of at least
    /// [`TRACKING_MIN_INTERVAL_NS`].
    last_rate: Option<u128>,
}

// SAFETY: `VvarUpdater` represents exclusive write ownership of the underlying `vvar`
// slot, and all concurrent readers (host or guest) synchronize via lock-free atomic
// seqlock operations. Moving a `VvarUpdater` to another thread preserves single-writer
// exclusivity.
unsafe impl Send for VvarUpdater {}

impl VvarUpdater {
    /// Initialize a fresh zeroed [`VvarData`] slot at `base` and construct a [`VvarUpdater`].
    ///
    /// Zeroes all payload fields first and publishes `seq = 0` with `Ordering::Release`.
    ///
    /// # Safety
    /// - `base` must point to at least 64 bytes of valid, writable, 64-byte-aligned memory
    ///   (typically a 4 KiB page allocated via `Host::alloc_region`).
    /// - The memory must remain mapped and unaliased by any other writer for the entire
    ///   lifetime of the returned [`VvarUpdater`].
    pub unsafe fn from_raw(base: *mut u8) -> Result<Self, VvarError> {
        let ptr = validate_vvar_ptr(base)?;
        // SAFETY: Caller guarantees exclusive write access to at least 64 aligned bytes.
        let slot = unsafe { ptr.as_ref() };
        slot._pad0.store(0, Ordering::Relaxed);
        slot.cntvct_base.store(0, Ordering::Relaxed);
        slot.mono_base_ns.store(0, Ordering::Relaxed);
        slot.real_base_ns.store(0, Ordering::Relaxed);
        slot.mult.store(0, Ordering::Relaxed);
        slot.shift.store(0, Ordering::Relaxed);
        slot.cntfrq_hz.store(0, Ordering::Relaxed);
        slot.clone_generation.store(0, Ordering::Relaxed);
        slot.mono_clamp_ns.store(0, Ordering::Relaxed);
        slot.seq.store(0, Ordering::Release);

        Ok(Self {
            ptr,
            calibrated: false,
            last_cntvct_base: 0,
            last_mono_base_ns: 0,
            last_real_base_ns: 0,
            last_mult: 0,
            last_shift: 0,
            last_cntfrq_hz: 0,
            last_mono_clamp_ns: 0,
            clone_generation: 0,
            last_sample: None,
            rate_origin: None,
            last_rate: None,
        })
    }

    /// Reattach a [`VvarUpdater`] to an already-populated [`VvarData`] slot on the
    /// **same host** (for example during a live warden upgrade where the hardware counter
    /// domain `CNTVCT_EL0` / `CNTFRQ_EL0` is unchanged).
    ///
    /// For cross-host snapshot restore (where the destination host's counter origin or
    /// frequency may differ), use [`Self::from_restored_raw`] instead.
    ///
    /// # Safety
    /// Same lifetime and exclusive-writer invariants as [`Self::from_raw`].
    pub unsafe fn from_existing_raw(base: *mut u8) -> Result<Self, VvarError> {
        let ptr = validate_vvar_ptr(base)?;
        // SAFETY: Caller guarantees valid memory and exclusive writer ownership.
        let slot = unsafe { ptr.as_ref() };
        let snap = slot
            .try_read_consistent()
            .ok_or(VvarError::InconsistentSeqlock)?;

        Ok(Self {
            ptr,
            calibrated: snap.is_calibrated(),
            last_cntvct_base: snap.cntvct_base,
            last_mono_base_ns: snap.mono_base_ns,
            last_real_base_ns: snap.real_base_ns,
            last_mult: snap.mult,
            last_shift: snap.shift,
            last_cntfrq_hz: snap.cntfrq_hz,
            last_mono_clamp_ns: snap.mono_clamp_ns.max(snap.mono_base_ns),
            clone_generation: snap.clone_generation,
            last_sample: None,
            rate_origin: None,
            last_rate: None,
        })
    }

    /// Attach a [`VvarUpdater`] to a restored snapshot's [`VvarData`] page on a
    /// (potentially different) destination host.
    ///
    /// Preserves `mono_clamp_ns` (high-water mark from the source host; call
    /// [`Self::freeze_for_snapshot`] on the source host before capturing memory) and
    /// `clone_generation`, while marking the counter uncalibrated (`calibrated = false`)
    /// and switching the page into syscall-fallback mode (`mult = 0, shift = 0`) until
    /// the destination host calls [`Self::calibrate`] or `calibrate_from_host`.
    ///
    /// This guarantees that the source host's `cntvct_base` is NEVER subtracted from the
    /// destination host's `CNTVCT_EL0` (preventing multi-day/year forward clock jumps or
    /// backward dips across host migrations).
    ///
    /// # Safety
    /// Same lifetime and exclusive-writer invariants as [`Self::from_raw`].
    pub unsafe fn from_restored_raw(base: *mut u8) -> Result<Self, VvarError> {
        let ptr = validate_vvar_ptr(base)?;
        // SAFETY: Caller guarantees valid memory and exclusive writer ownership.
        let slot = unsafe { ptr.as_ref() };
        let snap = slot
            .try_read_consistent()
            .ok_or(VvarError::InconsistentSeqlock)?;

        let clamp = snap.mono_clamp_ns.max(snap.mono_base_ns);
        let mut updater = Self {
            ptr,
            calibrated: false,
            last_cntvct_base: 0,
            last_mono_base_ns: clamp,
            last_real_base_ns: snap.real_base_ns,
            last_mult: 0,
            last_shift: 0,
            last_cntfrq_hz: 0,
            last_mono_clamp_ns: clamp,
            clone_generation: snap.clone_generation,
            last_sample: None,
            rate_origin: None,
            last_rate: None,
        };
        updater.set_fallback_required();
        Ok(updater)
    }

    /// Initialize a [`VvarUpdater`] over a [`HostRegion`] allocated with `Host::alloc_region`.
    ///
    /// # Safety
    /// `region` must remain live (not released via `Host::release_region`) and exclusively
    /// written through this [`VvarUpdater`] for the updater's entire lifetime.
    pub unsafe fn from_host_region(region: &HostRegion) -> Result<Self, VvarError> {
        if region.len < VDSO_PAGE_SIZE {
            return Err(VvarError::RegionTooSmall);
        }
        // SAFETY: Caller guarantees `region` stays mapped and exclusively written.
        unsafe { Self::from_raw(region.base as *mut u8) }
    }

    #[inline]
    fn slot(&self) -> &VvarAtomic {
        // SAFETY: `self.ptr` was validated on construction and remains live per caller contract.
        unsafe { self.ptr.as_ref() }
    }

    /// Return the raw read-only pointer to the underlying [`VvarData`] header.
    #[inline]
    pub fn vvar_ptr(&self) -> *const VvarData {
        self.ptr.as_ptr().cast::<VvarData>()
    }

    /// Read a consistent snapshot of the current [`VvarData`] via the seqlock protocol.
    #[inline]
    pub fn snapshot(&self) -> VvarData {
        self.slot().read_consistent()
    }

    /// Return the highest monotonic timestamp (ns) guaranteed published so far.
    #[inline]
    pub fn mono_clamp_ns(&self) -> u64 {
        self.last_mono_clamp_ns
    }

    /// Return the current sandbox `clone_generation` counter.
    #[inline]
    pub fn clone_generation(&self) -> u64 {
        self.clone_generation
    }

    /// Switch the `vvar` page into syscall-fallback mode (`mult = 0, shift = 0`) under the
    /// seqlock protocol while preserving `mono_clamp_ns` and `clone_generation`.
    ///
    /// While fallback mode is active, guest `__kernel_clock_gettime` and
    /// `__kernel_gettimeofday` automatically trap to `SYS_clock_gettime` / `SYS_gettimeofday`
    /// until [`Self::calibrate`] re-enables the zero-trap fast path.
    pub fn set_fallback_required(&mut self) -> VvarData {
        self.fall_back_with(|| 0, |_| {})
    }

    /// [`Self::set_fallback_required`] for a page guests are reading, without letting
    /// the clock they fall back to be behind the page.
    ///
    /// With readers held off (`seq` odd), a calibrated page reads `counter` and passes
    /// `raise_syscall_clock` the highest `CLOCK_MONOTONIC` value a fast-path read can
    /// have returned. The callback must make the caller's syscall clock at least that
    /// before it returns. The value also becomes `mono_clamp_ns`.
    pub fn fall_back_with(
        &mut self,
        counter: impl FnOnce() -> u64,
        raise_syscall_clock: impl FnOnce(u64),
    ) -> VvarData {
        let slot = self.slot();
        let old_seq = slot.seq.load(Ordering::Relaxed);
        debug_assert_eq!(old_seq & 1, 0, "seqlock must be even before write");
        let new_seq = old_seq.wrapping_add(2);

        // The full fence orders the odd store before the `counter` read, as in
        // `calibrate_inner`.
        slot.seq.store(old_seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::SeqCst);

        if self.calibrated {
            let floor = self.last_mono_clamp_ns.max(self.extrapolate(counter()));
            raise_syscall_clock(floor);
            self.last_mono_clamp_ns = floor;
        }

        let slot = self.slot();
        slot.mult.store(0, Ordering::Relaxed);
        slot.shift.store(0, Ordering::Relaxed);
        slot.mono_clamp_ns
            .store(self.last_mono_clamp_ns, Ordering::Relaxed);

        slot.seq.store(new_seq, Ordering::Release);

        self.calibrated = false;
        self.last_mult = 0;
        self.last_shift = 0;

        self.snapshot()
    }

    /// Freeze and advance `mono_clamp_ns` (and `mono_base_ns` / `real_base_ns` / `cntvct_base`)
    /// using the source host's `raw_counter` right before capturing a sandbox snapshot.
    ///
    /// Call this on the source host after pausing guest vCPUs and before copying guest memory,
    /// so that a subsequent restore onto a host with a lower `CNTVCT_EL0` or lower host
    /// `CLOCK_MONOTONIC` (via [`Self::from_restored_raw`] + [`Self::calibrate`]) can never
    /// observe monotonic time step backward. Keeps `(mult, shift, cntfrq_hz)` intact so
    /// resuming the same sandbox on the source host continues at full vDSO speed.
    pub fn freeze_for_snapshot(&mut self, raw_counter: u64) -> VvarData {
        let mut frozen_mono = self.last_mono_clamp_ns;
        let mut frozen_real = self.last_real_base_ns;
        if self.calibrated && raw_counter >= self.last_cntvct_base {
            let delta = raw_counter - self.last_cntvct_base;
            let extrapolated_mono = self.last_mono_base_ns.saturating_add(ticks_to_nanos_ceil(
                delta,
                self.last_mult,
                self.last_shift,
            ));
            if extrapolated_mono > frozen_mono {
                frozen_mono = extrapolated_mono;
            }
            frozen_real = self.last_real_base_ns.saturating_add(ticks_to_nanos(
                delta,
                self.last_mult,
                self.last_shift,
            ));
        }

        let slot = self.slot();
        let old_seq = slot.seq.load(Ordering::Relaxed);
        debug_assert_eq!(old_seq & 1, 0, "seqlock must be even before write");
        let new_seq = old_seq.wrapping_add(2);

        slot.seq.store(old_seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);

        if self.calibrated {
            slot.cntvct_base.store(raw_counter, Ordering::Relaxed);
        }
        slot.mono_base_ns.store(frozen_mono, Ordering::Relaxed);
        slot.real_base_ns.store(frozen_real, Ordering::Relaxed);
        slot.mono_clamp_ns.store(frozen_mono, Ordering::Relaxed);

        slot.seq.store(new_seq, Ordering::Release);

        if self.calibrated {
            self.last_cntvct_base = raw_counter;
        }
        self.last_mono_base_ns = frozen_mono;
        self.last_real_base_ns = frozen_real;
        self.last_mono_clamp_ns = frozen_mono;

        self.snapshot()
    }

    /// Freeze `vvar` for snapshot using the live Linux arm64 `CNTVCT_EL0` counter.
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    pub fn freeze_for_snapshot_from_host(&mut self) -> VvarData {
        self.freeze_for_snapshot(arm64::read_cntvct_el0())
    }

    /// Freeze `vvar` for snapshot using the live Linux x86-64 `RDTSC` counter
    /// (or clearing calibration via [`Self::set_fallback_required`] when
    /// invariant userspace TSC is unavailable so `cntvct_base` is never
    /// clobbered with `0`).
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn freeze_for_snapshot_from_host(&mut self) -> VvarData {
        self.freeze_for_snapshot_with_tsc(x86_64::has_invariant_tsc(), x86_64::read_tsc)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn freeze_for_snapshot_with_tsc<FRead>(
        &mut self,
        invariant_tsc: bool,
        read_tsc_fn: FRead,
    ) -> VvarData
    where
        FRead: FnOnce() -> u64,
    {
        if invariant_tsc {
            self.freeze_for_snapshot(read_tsc_fn())
        } else {
            self.set_fallback_required()
        }
    }

    /// Recalibrate the `vvar` timekeeping state under the seqlock protocol.
    ///
    /// Computes optimal `(mult, shift)` for `counter_freq_hz` and enforces monotonic
    /// clamping so that `mono_base_ns` never drops below either the previous
    /// `mono_clamp_ns` or (when recalibrating in the same counter frequency domain)
    /// what a guest reading `raw_counter` right before calibration would have extrapolated
    /// (rounded up via [`ticks_to_nanos_ceil`] to eliminate 1 ns floor-splitting dips across
    /// concurrent reads). `CLOCK_REALTIME` (`real_base_ns`) is intentionally NOT clamped so
    /// wall-clock NTP adjustments can step backward when required.
    pub fn calibrate(
        &mut self,
        host_mono_ns: u64,
        host_real_ns: u64,
        raw_counter: u64,
        counter_freq_hz: u64,
    ) -> Result<VvarData, VvarError> {
        self.calibrate_inner(
            host_mono_ns,
            host_real_ns,
            raw_counter,
            counter_freq_hz,
            false,
            || raw_counter,
        )
    }

    /// Recalibrate against clocks sampled at `sample_counter`, in the **same** counter
    /// domain as the previous calibration, tracking their rate instead of the nominal
    /// frequency.
    ///
    /// The published frequency is the counter rate measured against `host_mono_ns`
    /// since the previous sample, slewed so that any lead the monotonic clamp keeps over
    /// `host_mono_ns` drains over the next interval of the same length, and bounded to
    /// `±TRACKING_MAX_PPM` of that measured rate, so the vDSO clock follows the caller's
    /// clock (for example an NTP-disciplined `CLOCK_MONOTONIC`, however far it slews)
    /// without accumulating drift even when the nominal frequency is itself an estimate.
    /// Before an interval of [`TRACKING_MIN_INTERVAL_NS`] has been measured, and for a
    /// call sooner than that after the last sample (which is then kept), the last
    /// measured rate is published as is (the whole-run rate, or nominal, before one).
    /// A whole-run or interval rate more than `TRACKING_MAX_NOMINAL_ERROR_PPM` from
    /// nominal switches the page to syscall fallback through [`Self::fall_back_with`]
    /// (which is what `raise_syscall_clock` is for) and returns
    /// `Err(VvarError::InvalidFrequency)`. `CLOCK_REALTIME` keeps the same lead over
    /// `host_real_ns` as monotonic, so draining a lead never steps it backward.
    ///
    /// `publish_counter` is read after the seqlock goes odd and becomes the new line's
    /// base, so a reader that finished on the old line read an earlier counter value
    /// and a slower new rate can never step time backward for it.
    pub fn recalibrate_tracking(
        &mut self,
        host_mono_ns: u64,
        host_real_ns: u64,
        sample_counter: u64,
        nominal_freq_hz: u64,
        publish_counter: impl FnOnce() -> u64,
        raise_syscall_clock: impl FnOnce(u64),
    ) -> Result<VvarData, VvarError> {
        let Some(tracking) = self.tracking_freq(host_mono_ns, sample_counter, nominal_freq_hz)
        else {
            self.fall_back_with(publish_counter, raise_syscall_clock);
            return Err(VvarError::InvalidFrequency);
        };
        let data = self.calibrate_inner(
            host_mono_ns,
            host_real_ns,
            sample_counter,
            tracking.freq_hz,
            true,
            publish_counter,
        )?;
        if tracking.new_sample {
            self.last_sample = Some((sample_counter, host_mono_ns));
        }
        if let Some(rate) = tracking.measured_rate {
            self.last_rate = Some(rate);
        }
        self.rate_origin
            .get_or_insert((sample_counter, host_mono_ns));
        Ok(data)
    }

    /// What to publish, or `None` when the counter's whole-run or interval rate is too
    /// far from `nominal_freq_hz` to trust.
    fn tracking_freq(
        &self,
        host_mono_ns: u64,
        counter: u64,
        nominal_freq_hz: u64,
    ) -> Option<Tracking> {
        let nominal = u128::from(nominal_freq_hz);
        let trusted = |rate: u128| {
            rate.abs_diff(nominal) * 1_000_000 <= nominal * TRACKING_MAX_NOMINAL_ERROR_PPM
        };
        let mut center = nominal;
        if let Some((c0, m0)) = self.rate_origin
            && counter > c0
            && host_mono_ns.saturating_sub(m0) >= TRACKING_MIN_BASELINE_NS
        {
            center = u128::from(counter - c0) * 1_000_000_000 / u128::from(host_mono_ns - m0);
            if !trusted(center) {
                return None;
            }
        }
        let unmeasured = |new_sample| {
            Some(Tracking {
                freq_hz: u64::try_from(self.last_rate.unwrap_or(center)).ok()?,
                measured_rate: None,
                new_sample,
            })
        };
        let Some((prev_counter, prev_mono)) = self.last_sample else {
            return unmeasured(true);
        };
        if counter <= prev_counter || host_mono_ns <= prev_mono {
            return unmeasured(true);
        }
        let interval_ns = host_mono_ns - prev_mono;
        if interval_ns < TRACKING_MIN_INTERVAL_NS {
            return unmeasured(false);
        }
        let ticks = u128::from(counter - prev_counter);
        let interval_ns = u128::from(interval_ns);
        let rate = ticks * 1_000_000_000 / interval_ns;
        if !trusted(rate) {
            return None;
        }
        let freq = if self.calibrated {
            let lead_ns = u128::from(self.extrapolate(counter).saturating_sub(host_mono_ns));
            let bound = rate * TRACKING_MAX_PPM / 1_000_000;
            match interval_ns.checked_sub(lead_ns).filter(|&n| n > 0) {
                Some(target_ns) => {
                    (ticks * 1_000_000_000 / target_ns).clamp(rate - bound, rate + bound)
                }
                None => rate + bound,
            }
        } else {
            rate
        };
        Some(Tracking {
            freq_hz: u64::try_from(freq).ok()?,
            measured_rate: Some(rate),
            new_sample: true,
        })
    }

    /// Last published line evaluated at `counter`, rounded up.
    fn extrapolate(&self, counter: u64) -> u64 {
        self.last_mono_base_ns.saturating_add(ticks_to_nanos_ceil(
            counter.saturating_sub(self.last_cntvct_base),
            self.last_mult,
            self.last_shift,
        ))
    }

    fn calibrate_inner(
        &mut self,
        host_mono_ns: u64,
        host_real_ns: u64,
        sample_counter: u64,
        counter_freq_hz: u64,
        same_domain: bool,
        publish_counter: impl FnOnce() -> u64,
    ) -> Result<VvarData, VvarError> {
        let (mult, shift) =
            compute_mult_shift(counter_freq_hz).ok_or(VvarError::InvalidFrequency)?;

        let slot = self.slot();
        let old_seq = slot.seq.load(Ordering::Relaxed);
        debug_assert_eq!(old_seq & 1, 0, "seqlock must be even before write");
        let odd_seq = old_seq.wrapping_add(1);
        let new_seq = old_seq.wrapping_add(2);

        // Publish odd sequence number BEFORE mutating any payload fields; the full fence
        // also orders it before the `publish_counter` read below.
        slot.seq.store(odd_seq, Ordering::Relaxed);
        fence(Ordering::SeqCst);

        let raw_counter = publish_counter().max(sample_counter);
        let since_sample = if same_domain && !self.calibrated {
            // Guests in fallback read the tracked clock itself until now. Start the line
            // at the most that clock can have advanced since the sample: 1/64 is more
            // than any rate error tracking tolerates before it falls back.
            let ns = ticks_to_nanos_ceil(raw_counter - sample_counter, mult, shift);
            ns.saturating_add(ns.div_ceil(64))
        } else {
            ticks_to_nanos(raw_counter - sample_counter, mult, shift)
        };
        let host_mono_ns = host_mono_ns.saturating_add(since_sample);
        let host_real_ns = host_real_ns.saturating_add(since_sample);

        let mut floor_mono = self.last_mono_clamp_ns;
        if self.calibrated
            && (same_domain || counter_freq_hz == self.last_cntfrq_hz)
            && raw_counter >= self.last_cntvct_base
        {
            floor_mono = floor_mono.max(self.extrapolate(raw_counter));
        }
        let clamped_mono = host_mono_ns.max(floor_mono);
        // Tracking keeps realtime's lead equal to monotonic's so draining it is smooth;
        // a plain calibration publishes host realtime as is (it may step for NTP).
        let host_real_ns = if same_domain {
            host_real_ns.saturating_add(clamped_mono - host_mono_ns)
        } else {
            host_real_ns
        };

        slot.cntvct_base.store(raw_counter, Ordering::Relaxed);
        slot.mono_base_ns.store(clamped_mono, Ordering::Relaxed);
        slot.real_base_ns.store(host_real_ns, Ordering::Relaxed);
        slot.mult.store(mult, Ordering::Relaxed);
        slot.shift.store(shift, Ordering::Relaxed);
        slot.cntfrq_hz.store(counter_freq_hz, Ordering::Relaxed);
        slot.mono_clamp_ns.store(clamped_mono, Ordering::Relaxed);

        // Publish even sequence number AFTER all payload stores become visible.
        slot.seq.store(new_seq, Ordering::Release);

        self.calibrated = true;
        self.last_cntvct_base = raw_counter;
        self.last_mono_base_ns = clamped_mono;
        self.last_real_base_ns = host_real_ns;
        self.last_mult = mult;
        self.last_shift = shift;
        self.last_cntfrq_hz = counter_freq_hz;
        self.last_mono_clamp_ns = clamped_mono;

        Ok(VvarData {
            seq: new_seq,
            _pad0: 0,
            cntvct_base: raw_counter,
            mono_base_ns: clamped_mono,
            real_base_ns: host_real_ns,
            mult,
            shift,
            cntfrq_hz: counter_freq_hz,
            clone_generation: self.clone_generation,
            mono_clamp_ns: clamped_mono,
        })
    }

    /// Atomically increment `clone_generation` under the seqlock and return the new value.
    pub fn bump_clone_generation(&mut self) -> u64 {
        self.clone_generation = self.clone_generation.wrapping_add(1);
        let slot = self.slot();
        let old_seq = slot.seq.load(Ordering::Relaxed);
        debug_assert_eq!(old_seq & 1, 0, "seqlock must be even before write");

        slot.seq.store(old_seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        slot.clone_generation
            .store(self.clone_generation, Ordering::Relaxed);
        slot.seq.store(old_seq.wrapping_add(2), Ordering::Release);

        self.clone_generation
    }

    /// Bracket `clocks` with `read_counter` (up to [`SAMPLE_TRIES`] tries, skipping the
    /// update when even the narrowest bracket exceeds [`SAMPLE_MAX_NS`]) and recalibrate
    /// through [`Self::recalibrate_tracking`].
    #[cfg_attr(
        not(any(
            test,
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            )
        )),
        allow(dead_code)
    )]
    fn calibrate_with_counter(
        &mut self,
        freq_hz: u64,
        read_counter: impl FnMut() -> u64,
        publish_counter: impl FnOnce() -> u64,
        clocks: impl FnMut() -> (u64, u64),
        raise_syscall_clock: impl FnOnce(u64),
    ) -> Result<VvarData, VvarError> {
        if freq_hz == 0 {
            self.fall_back_with(publish_counter, raise_syscall_clock);
            return Err(VvarError::InvalidFrequency);
        }
        let Some((counter, mono_ns, real_ns)) =
            sample_clocks_bracketed(freq_hz, read_counter, clocks)
        else {
            return Ok(self.snapshot());
        };
        self.recalibrate_tracking(
            mono_ns,
            real_ns,
            counter,
            freq_hz,
            publish_counter,
            raise_syscall_clock,
        )
    }

    /// Sample `CNTVCT_EL0`, `CNTFRQ_EL0`, and host monotonic/realtime clocks on Linux arm64
    /// and publish a calibrated snapshot under the seqlock.
    ///
    /// Standalone / test helper: passes a no-op `raise_syscall_clock` callback because there
    /// is no rebased sandbox syscall clock to synchronize with. The warden uses
    /// [`Self::calibrate_with_clocks`] through [`PooledVvar`].
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    pub fn calibrate_from_host(
        &mut self,
        host: &dyn rvisor_kernel_core::Host,
    ) -> Result<VvarData, VvarError> {
        self.calibrate_with_clocks(|| (host.monotonic_nanos(), host.realtime_nanos()), |_| {})
    }

    /// Track caller-supplied `(monotonic_ns, realtime_ns)` clocks (for example a
    /// sandbox's rebased guest clocks) via [`Self::recalibrate_tracking`], sampling
    /// them between two reads of `CNTVCT_EL0` (up to [`SAMPLE_TRIES`] tries, skipping the
    /// update when even the narrowest bracket exceeds [`SAMPLE_MAX_NS`]).
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    pub fn calibrate_with_clocks(
        &mut self,
        clocks: impl FnMut() -> (u64, u64),
        raise_syscall_clock: impl FnOnce(u64),
    ) -> Result<VvarData, VvarError> {
        let freq_hz = arm64::read_cntfrq_el0();
        self.calibrate_with_counter(
            freq_hz,
            arm64::read_cntvct_el0,
            arm64::read_cntvct_el0_after_stores,
            clocks,
            raise_syscall_clock,
        )
    }

    /// [`Self::fall_back_with`] on `CNTVCT_EL0`.
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    pub fn fall_back_from_host(&mut self, raise_syscall_clock: impl FnOnce(u64)) -> VvarData {
        self.fall_back_with(arm64::read_cntvct_el0_after_stores, raise_syscall_clock)
    }

    /// Track caller-supplied `(monotonic_ns, realtime_ns)` clocks via
    /// [`Self::recalibrate_tracking`], sampling them between two `RDTSC` reads against
    /// the process-wide TSC frequency estimate (up to [`SAMPLE_TRIES`] tries, skipping the
    /// update when even the narrowest bracket exceeds [`SAMPLE_MAX_NS`]; syscall fallback
    /// without an invariant TSC).
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn calibrate_with_clocks(
        &mut self,
        clocks: impl FnMut() -> (u64, u64),
        raise_syscall_clock: impl FnOnce(u64),
    ) -> Result<VvarData, VvarError> {
        let Some(freq_hz) = rvisor_kernel_core::try_host().and_then(x86_64::calibrate_tsc_freq_hz)
        else {
            self.fall_back_from_host(raise_syscall_clock);
            return Err(VvarError::InvalidFrequency);
        };
        self.calibrate_with_counter(
            freq_hz,
            x86_64::read_tsc,
            x86_64::read_tsc,
            clocks,
            raise_syscall_clock,
        )
    }

    /// [`Self::fall_back_with`] on `RDTSC`.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn fall_back_from_host(&mut self, raise_syscall_clock: impl FnOnce(u64)) -> VvarData {
        self.fall_back_with(x86_64::read_tsc, raise_syscall_clock)
    }

    /// Hosts without a wired vDSO counter are always in syscall-fallback mode.
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    pub fn fall_back_from_host(&mut self, _raise_syscall_clock: impl FnOnce(u64)) -> VvarData {
        self.set_fallback_required()
    }

    /// Hosts without a wired vDSO counter keep the page in syscall-fallback mode.
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    pub fn calibrate_with_clocks(
        &mut self,
        _clocks: impl FnMut() -> (u64, u64),
        _raise_syscall_clock: impl FnOnce(u64),
    ) -> Result<VvarData, VvarError> {
        self.set_fallback_required();
        Err(VvarError::InvalidFrequency)
    }

    /// Hosts without a wired vDSO counter keep the page in syscall-fallback mode.
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    pub fn freeze_for_snapshot_from_host(&mut self) -> VvarData {
        self.set_fallback_required()
    }

    /// Restart the seqlock at `seed` (made even) on a page no reader runs on yet.
    ///
    /// A thread snapshotted in the middle of a vDSO read resumes on the restored
    /// sandbox's fresh page holding the old page's `seq`; distinct seeds make it retry
    /// instead of mixing the two pages' fields.
    pub fn seed_seq(&mut self, seed: u32) {
        self.slot().seq.store(seed & !1, Ordering::Release);
    }

    /// Publish `generation` (for example the sandbox epoch after a restore or clone)
    /// as `clone_generation` under the seqlock.
    pub fn set_clone_generation(&mut self, generation: u64) {
        if generation != self.clone_generation {
            self.clone_generation = generation.wrapping_sub(1);
            self.bump_clone_generation();
        }
    }

    /// Sample `RDTSC`, calibrated TSC frequency, and host monotonic/realtime clocks on
    /// Linux x86-64 and publish a calibrated snapshot under the seqlock.
    ///
    /// Standalone / test helper: does not synchronize a rebased sandbox syscall clock.
    /// The warden uses [`Self::calibrate_with_clocks`] through [`PooledVvar`].
    ///
    /// If invariant userspace TSC is unavailable or frequency calibration fails, switches
    /// `vvar` into syscall-fallback mode (`mult = 0, shift = 0`) and returns
    /// `Err(VvarError::InvalidFrequency)`.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn calibrate_from_host(
        &mut self,
        host: &dyn rvisor_kernel_core::Host,
    ) -> Result<VvarData, VvarError> {
        self.calibrate_from_host_with_tsc(host, x86_64::calibrate_tsc_freq_hz, x86_64::read_tsc)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn calibrate_from_host_with_tsc<FCal, FRead>(
        &mut self,
        host: &dyn rvisor_kernel_core::Host,
        calibrate_fn: FCal,
        mut read_tsc_fn: FRead,
    ) -> Result<VvarData, VvarError>
    where
        FCal: FnOnce(&dyn rvisor_kernel_core::Host) -> Option<u64>,
        FRead: FnMut() -> u64,
    {
        let Some(freq_hz) = calibrate_fn(host) else {
            self.set_fallback_required();
            return Err(VvarError::InvalidFrequency);
        };
        let c0 = read_tsc_fn();
        let mono_ns = host.monotonic_nanos();
        let real_ns = host.realtime_nanos();
        let c1 = read_tsc_fn();
        // Midpoint brackets both host clock reads while strictly preceding our seqlock
        // Release store, guaranteeing any guest reading after Release observes `tsc >= counter`.
        let counter = c0.wrapping_add(c1.wrapping_sub(c0) / 2);
        self.calibrate(mono_ns, real_ns, counter, freq_hz)
    }
}

/// [`VvarUpdater`] over a one-page `vvar` extent in an [`ExtentPool`] (the page a
/// guest memory manager maps read-only into every address space).
///
/// Holds its own reference on the extent, so the page stays resident for as long
/// as the updater can write to it.
pub struct PooledVvar {
    updater: VvarUpdater,
    pool: Arc<ExtentPool>,
    slice: ExtentSlice,
}

impl PooledVvar {
    /// Zero the `vvar` record in `slice` and take ownership of writing it.
    ///
    /// The caller must not create a second writer for the same extent.
    pub fn new(pool: Arc<ExtentPool>, slice: ExtentSlice) -> Result<Self, VdsoInstallError> {
        if slice.page_count != 1 {
            return Err(VvarError::RegionTooSmall.into());
        }
        let slice = pool.share_range(slice)?;
        let ptr = match pool.host_ptr(slice) {
            Ok(p) => p,
            Err(e) => {
                let _ = pool.release_range(slice);
                return Err(e.into());
            }
        };
        // SAFETY: `ptr` is the page-aligned start of a resident 4 KiB extent page that
        // stays mapped while `self.slice` holds its reference (released in `Drop`, after
        // which `updater` is never used). Guests map it read-only and the caller
        // guarantees no second writer.
        let updater = match unsafe { VvarUpdater::from_raw(ptr) } {
            Ok(u) => u,
            Err(e) => {
                let _ = pool.release_range(slice);
                return Err(e.into());
            }
        };
        Ok(Self {
            updater,
            pool,
            slice,
        })
    }

    /// Borrow the updater (calibration, snapshot freeze, clone generation).
    pub fn updater_mut(&mut self) -> &mut VvarUpdater {
        &mut self.updater
    }
}

impl Drop for PooledVvar {
    fn drop(&mut self) {
        let _ = self.pool.release_range(self.slice);
    }
}

fn validate_vvar_ptr(base: *mut u8) -> Result<NonNull<VvarAtomic>, VvarError> {
    if base.is_null() {
        return Err(VvarError::NullBase);
    }
    if !(base as usize).is_multiple_of(align_of::<VvarAtomic>()) {
        return Err(VvarError::UnalignedBase);
    }
    Ok(NonNull::new(base.cast::<VvarAtomic>()).expect("checked non-null"))
}

/// 4 KiB page-aligned interior-mutable backing buffer for cross-platform `vvar` testing.
///
/// Wrapped in [`UnsafeCell`] so all raw pointers to the [`VvarAtomic`] header are derived
/// strictly via `UnsafeCell::get()` without ever forming `&[u8; 4096]` aliases.
#[repr(C, align(4096))]
struct AlignedPage(UnsafeCell<[u8; VDSO_PAGE_SIZE]>);

// SAFETY: All reads and writes to `AlignedPage` synchronize through the lock-free
// atomic seqlock header (`VvarAtomic`) with at most one writer (`VvarUpdater`).
unsafe impl Sync for AlignedPage {}

/// Owned 4 KiB page-aligned `vvar` allocation with safe accessors for cross-platform tests.
pub struct VvarPage {
    buf: Box<AlignedPage>,
}

impl Default for VvarPage {
    fn default() -> Self {
        Self::new()
    }
}

impl VvarPage {
    /// Allocate a zero-initialized, 4 KiB-aligned `vvar` page on the heap.
    pub fn new() -> Self {
        Self {
            buf: Box::new(AlignedPage(UnsafeCell::new([0u8; VDSO_PAGE_SIZE]))),
        }
    }

    /// Return a raw read-only pointer to the [`VvarData`] header at offset 0,
    /// derived strictly through [`UnsafeCell::get`].
    pub fn as_vvar_ptr(&self) -> *const VvarData {
        self.buf.0.get().cast::<VvarData>().cast_const()
    }

    /// Return a raw mutable pointer to the start of the 4 KiB page,
    /// derived strictly through [`UnsafeCell::get`].
    ///
    /// Callers sharing this `VvarPage` across threads (e.g. via `Arc<VvarPage>`) should
    /// wrap the `VvarPage` in `Arc` *before* calling `as_mut_ptr()` so the inner `Box`
    /// is never moved after capturing the raw pointer, and must ensure at most one
    /// [`VvarUpdater`] writes through it.
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.buf.0.get().cast::<u8>()
    }

    /// Read a consistent [`VvarData`] snapshot using the seqlock protocol.
    pub fn snapshot(&self) -> VvarData {
        // SAFETY: `self.buf` is 4096-byte aligned (>= 64), backed by `UnsafeCell`,
        // and owned for `&self`.
        unsafe { read_vvar_consistent(self.as_vvar_ptr()) }
    }

    /// Perform a single non-blocking seqlock read attempt.
    pub fn try_snapshot(&self) -> Option<VvarData> {
        // SAFETY: `self.buf` is 4096-byte aligned (>= 64), backed by `UnsafeCell`,
        // and owned for `&self`.
        unsafe { try_read_vvar_consistent(self.as_vvar_ptr()) }
    }

    /// Directly set the raw `seq` word (intended for testing odd-seqlock torn-read rejection).
    pub fn store_raw_seq_for_test(&self, seq: u32) {
        // SAFETY: `self.buf` is 4096-byte aligned, backed by `UnsafeCell`, and starts
        // with `VvarAtomic.seq`; pointer derived strictly via `UnsafeCell::get()`.
        let slot = unsafe { &*self.buf.0.get().cast::<VvarAtomic>() };
        slot.seq.store(seq, Ordering::Release);
    }
}

// ============================================================================
// Pure-safe ELF64 SysV `.hash` / `.dynsym` vDSO resolver
// ============================================================================

const DT_NULL: u64 = 0;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_STRSZ: u64 = 10;
const DT_SYMENT: u64 = 11;
const DT_SONAME: u64 = 14;

const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;
const ELF64_DYN_SIZE: usize = 16;
const ELF64_SYM_SIZE: usize = 24;
const SHN_UNDEF: u16 = 0;
const SHN_ABS: u16 = 0xFFF1;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;
const STT_FUNC: u8 = 2;

/// Standard SysV ELF symbol hash function (`elf_hash` from System V gABI).
pub const fn elf_sysv_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    let mut i = 0;
    while i < name.len() {
        h = (h << 4).wrapping_add(name[i] as u32);
        let g = h & 0xF000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
        i += 1;
    }
    h
}

#[inline]
fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_u64_le(bytes: &[u8], off: usize) -> Option<u64> {
    let slice = bytes.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

struct ParsedDynamic {
    hash_off: usize,
    strtab_off: usize,
    symtab_off: usize,
    strsz: usize,
    soname_off: Option<usize>,
}

fn parse_vdso_dynamic(image: &[u8]) -> Option<ParsedDynamic> {
    if image.len() < ELF64_EHDR_SIZE {
        return None;
    }
    if image.get(0..4)? != ELF_MAGIC
        || *image.get(4)? != ELFCLASS64
        || *image.get(5)? != ELFDATA2LSB
        || *image.get(6)? != EV_CURRENT
    {
        return None;
    }
    let e_type = read_u16_le(image, 16)?;
    if e_type != ET_DYN {
        return None;
    }
    let e_phoff = usize::try_from(read_u64_le(image, 32)?).ok()?;
    let e_phentsize = usize::from(read_u16_le(image, 54)?);
    let e_phnum = usize::from(read_u16_le(image, 56)?);
    if e_phentsize != ELF64_PHDR_SIZE || e_phnum == 0 {
        return None;
    }

    let mut load_seg: Option<(u64, u64, u64)> = None; // (p_vaddr, p_offset, p_filesz)
    let mut dyn_seg: Option<(usize, usize)> = None; // (p_offset, p_filesz)

    for i in 0..e_phnum {
        let ph = e_phoff.checked_add(i.checked_mul(e_phentsize)?)?;
        let p_type = read_u32_le(image, ph)?;
        let p_offset = read_u64_le(image, ph + 8)?;
        let p_vaddr = read_u64_le(image, ph + 16)?;
        let p_filesz = read_u64_le(image, ph + 32)?;

        if p_type == PT_LOAD && load_seg.is_none() {
            load_seg = Some((p_vaddr, p_offset, p_filesz));
        } else if p_type == PT_DYNAMIC && dyn_seg.is_none() {
            let off = usize::try_from(p_offset).ok()?;
            let sz = usize::try_from(p_filesz).ok()?;
            if off.checked_add(sz)? <= image.len() {
                dyn_seg = Some((off, sz));
            }
        }
    }

    let (load_vaddr, load_offset, load_filesz) = load_seg?;
    let (dyn_off, dyn_sz) = dyn_seg?;

    let vaddr_to_off = |va: u64| -> Option<usize> {
        let rel = va.checked_sub(load_vaddr)?;
        if rel > load_filesz {
            return None;
        }
        let off = load_offset.checked_add(rel)?;
        usize::try_from(off).ok()
    };

    let mut hash_va = None;
    let mut strtab_va = None;
    let mut symtab_va = None;
    let mut strsz = None;
    let mut syment = None;
    let mut soname_off = None;

    let entry_count = dyn_sz / ELF64_DYN_SIZE;
    for i in 0..entry_count {
        let off = dyn_off.checked_add(i.checked_mul(ELF64_DYN_SIZE)?)?;
        let tag = read_u64_le(image, off)?;
        let val = read_u64_le(image, off + 8)?;
        match tag {
            DT_NULL => break,
            DT_HASH => hash_va = Some(val),
            DT_STRTAB => strtab_va = Some(val),
            DT_SYMTAB => symtab_va = Some(val),
            DT_STRSZ => strsz = usize::try_from(val).ok(),
            DT_SYMENT => syment = usize::try_from(val).ok(),
            DT_SONAME => soname_off = usize::try_from(val).ok(),
            _ => {}
        }
    }

    if syment != Some(ELF64_SYM_SIZE) {
        return None;
    }

    let hash_off = vaddr_to_off(hash_va?)?;
    let strtab_off = vaddr_to_off(strtab_va?)?;
    let symtab_off = vaddr_to_off(symtab_va?)?;
    let strsz = strsz?;
    if strtab_off.checked_add(strsz)? > image.len() {
        return None;
    }

    Some(ParsedDynamic {
        hash_off,
        strtab_off,
        symtab_off,
        strsz,
        soname_off,
    })
}

fn read_cstr(strtab: &[u8], off: usize) -> Option<&[u8]> {
    let tail = strtab.get(off..)?;
    let nul = tail.iter().position(|&b| b == 0)?;
    Some(&tail[..nul])
}

/// Resolve a dynamic function symbol in an ELF64 `ET_DYN` vDSO image via `PT_DYNAMIC`,
/// SysV `.hash`, `.dynsym`, and `.dynstr` (matching glibc/musl `AT_SYSINFO_EHDR` lookup).
///
/// Requires a defined non-absolute function symbol (`st_shndx != SHN_UNDEF`,
/// `st_shndx != SHN_ABS`, `STT_FUNC`, and `STB_GLOBAL` or `STB_WEAK`), rejecting version
/// tag markers such as `LINUX_2.6.39`.
///
/// Returns `Some(st_value)` (the offset of the function relative to the vDSO load base)
/// if found, or `None` otherwise.
pub fn lookup_vdso_symbol(image: &[u8], name: &str) -> Option<u64> {
    let dyn_info = parse_vdso_dynamic(image)?;
    let strtab = image.get(dyn_info.strtab_off..dyn_info.strtab_off + dyn_info.strsz)?;

    let nbucket = usize::try_from(read_u32_le(image, dyn_info.hash_off)?).ok()?;
    let nchain = usize::try_from(read_u32_le(image, dyn_info.hash_off.checked_add(4)?)?).ok()?;
    if nbucket == 0 || nchain == 0 {
        return None;
    }

    let buckets_off = dyn_info.hash_off.checked_add(8)?;
    let chains_off = buckets_off.checked_add(nbucket.checked_mul(4)?)?;
    let hash_end = chains_off.checked_add(nchain.checked_mul(4)?)?;
    if hash_end > image.len() {
        return None;
    }

    let target = name.as_bytes();
    let bucket_idx = (elf_sysv_hash(target) as usize) % nbucket;
    let mut sym_idx = usize::try_from(read_u32_le(image, buckets_off + bucket_idx * 4)?).ok()?;

    // Cap chain traversal at `nchain` steps so malformed cyclic hash tables never hang.
    for _ in 0..nchain {
        if sym_idx == 0 {
            return None;
        }
        if sym_idx >= nchain {
            return None;
        }
        let sym_off = dyn_info
            .symtab_off
            .checked_add(sym_idx.checked_mul(ELF64_SYM_SIZE)?)?;
        let st_name = usize::try_from(read_u32_le(image, sym_off)?).ok()?;
        let st_info = *image.get(sym_off + 4)?;
        let st_shndx = read_u16_le(image, sym_off + 6)?;
        let st_value = read_u64_le(image, sym_off + 8)?;

        let bind = st_info >> 4;
        let sym_type = st_info & 0x0F;
        if st_shndx != SHN_UNDEF
            && st_shndx != SHN_ABS
            && sym_type == STT_FUNC
            && (bind == STB_GLOBAL || bind == STB_WEAK)
            && read_cstr(strtab, st_name) == Some(target)
        {
            return Some(st_value);
        }

        sym_idx = usize::try_from(read_u32_le(image, chains_off + sym_idx * 4)?).ok()?;
    }

    None
}

/// Extract the `DT_SONAME` string (e.g. `"linux-vdso.so.1"`) from an ELF64 `ET_DYN` vDSO image.
pub fn lookup_vdso_soname(image: &[u8]) -> Option<&str> {
    let dyn_info = parse_vdso_dynamic(image)?;
    let strtab = image.get(dyn_info.strtab_off..dyn_info.strtab_off + dyn_info.strsz)?;
    let bytes = read_cstr(strtab, dyn_info.soname_off?)?;
    core::str::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_updater() -> (VvarPage, VvarUpdater) {
        let page = VvarPage::new();
        // SAFETY: `page` stays alive and pinned on the heap inside `Box<AlignedPage>` for
        // the test; `updater` is the sole writer.
        let updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("VvarUpdater");
        (page, updater)
    }

    #[test]
    fn bracketed_sampling_stops_early_on_good_bracket_and_picks_narrowest() {
        // 1 GHz => 1 tick = 1 ns. SAMPLE_GOOD_NS = 2_000, SAMPLE_MAX_NS = 20_000.
        let freq = 1_000_000_000u64;

        // 1. Stops early on try 2 once width <= SAMPLE_GOOD_NS.
        let brackets = [(100u64, 5_100u64), (10_000, 11_000), (20_000, 20_100)];
        let mut idx = 0usize;
        let mut calls = 0usize;
        let res = sample_clocks_bracketed(
            freq,
            || {
                let (c0, c1) = brackets[idx / 2];
                let val = if idx.is_multiple_of(2) { c0 } else { c1 };
                idx += 1;
                val
            },
            || {
                calls += 1;
                (calls as u64 * 1_000, calls as u64 * 2_000)
            },
        );
        assert_eq!(res, Some((10_500, 2_000, 4_000)));
        assert_eq!(calls, 2, "must stop early on <= SAMPLE_GOOD_NS");

        // 2. No try <= SAMPLE_GOOD_NS, picks narrowest <= SAMPLE_MAX_NS across SAMPLE_TRIES.
        let widths = [15_000u64, 8_000, 19_000, 5_000, 12_000];
        let mut try_i = 0usize;
        let mut half = 0usize;
        let mut clock_calls = 0u64;
        let res = sample_clocks_bracketed(
            freq,
            || {
                let base = 100_000 + try_i as u64 * 50_000;
                let w = widths[try_i];
                if half == 0 {
                    half = 1;
                    base
                } else {
                    half = 0;
                    try_i += 1;
                    base + w
                }
            },
            || {
                clock_calls += 1;
                (clock_calls, clock_calls * 10)
            },
        );
        // Narrowest is index 3 (width 5_000, base = 250_000, mid = 252_500, mono = 4).
        assert_eq!(res, Some((252_500, 4, 40)));
        assert_eq!(try_i, SAMPLE_TRIES);

        // 3. Every try exceeds SAMPLE_MAX_NS -> None (skip calibration).
        let mut t = 0u64;
        let res = sample_clocks_bracketed(
            freq,
            || {
                let out = t;
                t += SAMPLE_MAX_NS + 1_000;
                out
            },
            || (1_000_000, 2_000_000),
        );
        assert_eq!(res, None);
    }

    #[test]
    fn calibrate_with_counter_skips_when_all_brackets_are_too_wide() {
        let (_page, mut u) = make_updater();
        let freq = 1_000_000_000u64;

        // First calibration succeeds with a tight 100 ns bracket.
        let mut reads = [1_000u64, 1_100u64].into_iter();
        let d1 = u
            .calibrate_with_counter(
                freq,
                || reads.next().unwrap(),
                || 1_200,
                || (10_000_000, 20_000_000),
                |_| {},
            )
            .expect("first calibration");
        assert!(d1.is_calibrated());

        // Second calibration has every bracket > SAMPLE_MAX_NS: must skip without changing
        // seq, vvar fields, or last_sample.
        let mut c = 1_000_000_000u64;
        let d2 = u
            .calibrate_with_counter(
                freq,
                || {
                    let v = c;
                    c += SAMPLE_MAX_NS + 5_000;
                    v
                },
                || panic!("publish_counter must not run when sample is skipped"),
                || (2_000_000_000, 2_020_000_000),
                |_| panic!("raise_syscall_clock must not run when sample is skipped"),
            )
            .expect("skipped calibration returns current snapshot");
        assert_eq!(d2, d1);
        assert_eq!(u.last_sample, Some((1_050, 10_000_000)));
    }

    #[test]
    fn short_interval_after_off_period_calibration_keeps_previous_sample_and_rate() {
        // Issue #438: an off-period calibration (e.g. thaw after snapshot) sooner than
        // TRACKING_MIN_INTERVAL_NS must not divide sample noise by a tiny interval.
        let (_page, mut u) = make_updater();
        let nominal = 1_000_000_000u64;
        let true_rate = 1_000_200_000u64; // +200 ppm from nominal

        let mut mono = 10_000_000_000u64;
        let mut real = 1_700_000_000_000_000_000u64;
        let mut ctr = 1_000_000_000u64;

        // t = 0: initial calibration (publishes nominal).
        u.recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
            .expect("t=0");

        // t = 1s: establishes measured rate (+200 ppm).
        mono += 1_000_000_000;
        real += 1_000_000_000;
        ctr += true_rate;
        let d1 = u
            .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
            .expect("t=1s");
        assert_eq!(u.last_rate, Some(u128::from(true_rate)));
        let saved_sample = u.last_sample;

        // t = 1.001s (1 ms later, with 500 ns sample noise = 500 ppm if divided by 1 ms!):
        // must publish last_rate and keep saved_sample unchanged.
        let noisy_mono = mono + 1_000_000 + 500;
        let noisy_real = real + 1_000_000 + 500;
        let short_ctr = ctr + true_rate / 1_000;
        let d_short = u
            .recalibrate_tracking(
                noisy_mono,
                noisy_real,
                short_ctr,
                nominal,
                || short_ctr,
                |_| {},
            )
            .expect("short interval");
        assert_eq!(d_short.cntfrq_hz, true_rate);
        assert_eq!(
            u.last_sample, saved_sample,
            "short interval must keep older sample"
        );
        assert!(d_short.mono_base_ns >= d1.mono_base_ns);

        // t = 2s (full 1 s after saved_sample): measures the exact true_rate (no 500 ppm
        // noise spike from the 1 ms off-period call) and slews to drain the remaining ~200 us
        // initial lead over the next second.
        mono += 1_000_000_000;
        real += 1_000_000_000;
        ctr += true_rate;
        let _d2 = u
            .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
            .expect("t=2s");
        assert_eq!(
            u.last_rate,
            Some(u128::from(true_rate)),
            "full interval after short calibration must recover true rate without noise amplification"
        );

        // t = 3s: the initial 200 us lead has drained, so published frequency settles to true_rate.
        mono += 1_000_000_000;
        real += 1_000_000_000;
        ctr += true_rate;
        let d3 = u
            .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
            .expect("t=3s");
        assert!(
            d3.cntfrq_hz.abs_diff(true_rate) <= 1_000,
            "published frequency should settle to true rate once lead drains: got {}",
            d3.cntfrq_hz
        );
    }

    #[test]
    fn tracking_follows_host_slew_beyond_500_ppm_without_unbounded_lead() {
        // Issue #439: host runs at nominal for 10 s, then slews by +2,000 ppm (host clock
        // runs 0.2% slower than counter, still within TRACKING_MAX_NOMINAL_ERROR_PPM = 10,000).
        // Lead must stay bounded and drain back near zero instead of growing 1.5 ms/s forever.
        let (_page, mut u) = make_updater();
        let nominal = 1_000_000_000u64;
        let mut mono = 1_000_000_000u64;
        let mut real = 1_700_000_000_000_000_000u64;
        let mut ctr = 0u64;

        let mut prev_mono_base = 0u64;
        for _ in 0..10 {
            let d = u
                .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
                .expect("nominal phase");
            assert!(d.mono_base_ns >= prev_mono_base);
            prev_mono_base = d.mono_base_ns;
            mono += 1_000_000_000;
            real += 1_000_000_000;
            ctr += nominal;
        }

        // Now host clock advances 0.2% slower per counter second (+2,000 ppm counter rate).
        let slewed_ticks_per_host_sec = 1_002_000_000u64;
        let mut max_lead_ns = 0u64;
        let mut last_lead_ns = 0u64;
        for _ in 0..20 {
            let d = u
                .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
                .expect("slewed phase");
            assert!(d.mono_base_ns >= prev_mono_base, "monotonicity violated");
            prev_mono_base = d.mono_base_ns;
            last_lead_ns = d.mono_base_ns.saturating_sub(mono);
            max_lead_ns = max_lead_ns.max(last_lead_ns);
            mono += 1_000_000_000;
            real += 1_000_000_000;
            ctr += slewed_ticks_per_host_sec;
        }
        // Only the single transition interval's ~2 ms transient lead can appear, and after
        // 20 seconds of draining at up to 500 ppm/s it must have drained back to ~0.
        assert!(
            max_lead_ns <= 3_000_000,
            "lead grew unboundedly during 2000 ppm slew: max_lead_ns={max_lead_ns}"
        );
        assert!(
            last_lead_ns <= 10_000,
            "transient lead did not drain after 20 s: last_lead_ns={last_lead_ns}"
        );

        // An extreme slew exceeding TRACKING_MAX_NOMINAL_ERROR_PPM (e.g. +20,000 ppm) falls
        // back to syscalls and raises the syscall clock so no unbounded lead can persist.
        mono += 1_000_000_000;
        real += 1_000_000_000;
        ctr += 1_020_000_000;
        let mut raised_to = None;
        let err = u.recalibrate_tracking(mono, real, ctr, nominal, || ctr, |f| raised_to = Some(f));
        assert_eq!(err, Err(VvarError::InvalidFrequency));
        assert!(raised_to.is_some());
        assert!(!u.snapshot().is_calibrated());
    }
}
