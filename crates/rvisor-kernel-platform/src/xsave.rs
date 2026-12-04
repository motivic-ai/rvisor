//! The host's XSAVE layout, and the image `SeccompTrapPlatform` and `PtracePlatform`
//! carry through `get_fp_state` / `set_fp_state` on x86-64.
//!
//! The image is the standard-format (not compacted) XSAVE area Linux writes into a
//! signal frame on this host: `size` bytes, `xstate_bv` at 512, components at the
//! offsets `CPUID` leaf `0xD` gives. `caps().fp_state` is
//! `xsave_fp_layout(size, user_mask)`.
//!
//! - An image read from the host goes through [`HostXsave::filter`] with `user_mask`:
//!   bytes 416..512, the header's reserved words, and every component whose `xstate_bv`
//!   bit is clear come out zero (initial configuration), so nothing stale from a stub
//!   stack reaches the kernel or the guest.
//! - An image on its way to the host goes through it with `guest_mask`: x87, SSE, AVX,
//!   AVX-512 and APX only, `MXCSR` clamped to the host's mask, header clean. A component the
//!   image does not name is initialised.
//! - Components outside `guest_mask` (`PKRU`; anything newer) are never loaded from an
//!   image. The backends leave the host thread's own value in place, and an image read
//!   back shows that value. A guest's `PKRU` is therefore whatever its current host
//!   thread holds: `WRPKRU` works, but the value is neither reset on handler entry nor
//!   restored by `rt_sigreturn`, and it does not follow a vCPU to another thread.
//!   An image read back before the vCPU next runs (after a `set_fp_state`, or while it
//!   holds no thread) shows `PKRU` in its initial state instead.

use std::sync::OnceLock;

use rvisor_kernel_arch::FpStateLayout;
#[cfg(test)]
use rvisor_kernel_arch::x86_64::XFEATURE_MASK_OPMASK;
use rvisor_kernel_arch::x86_64::{
    FXSAVE_FP_LAYOUT, FXSAVE_REGS_SIZE, FpState, XFEATURE_MASK_AVX512, XFEATURE_MASK_FP,
    XFEATURE_MASK_FPSSE, XFEATURE_MASK_SSE, XFEATURE_MASK_VECTOR, XFEATURE_MASK_YMM,
    XSAVE_XSTATE_BV_OFFSET, XSTATE_MIN_SIZE, xsave_fp_layout,
};

/// AMX tile data: enabled in `XCR0` by Linux but absent from signal frames and task state
/// until a process asks for it (`ARCH_REQ_XCOMP_PERM`), which a guest cannot do natively.
pub(crate) const XFEATURE_MASK_XTILE_DATA: u64 = 1 << 18;
const MXCSR_OFFSET: usize = 24;
const MXCSR_MASK_OFFSET: usize = 28;
const XMM_OFFSET: usize = 160;

struct Component {
    bit: u64,
    offset: usize,
    len: usize,
}

pub(crate) struct HostXsave {
    /// Image size: `xstate_size` of a signal frame on this host (512 without `XSAVE`).
    pub size: usize,
    /// `xfeatures` of a signal frame on this host.
    pub user_mask: u64,
    /// The components `set_fp_state` loads: `user_mask` ∩ x87, SSE, AVX, AVX-512, APX.
    pub guest_mask: u64,
    pub mxcsr_mask: u32,
    components: Vec<Component>,
}

impl HostXsave {
    pub fn get() -> &'static Self {
        static HOST: OnceLock<HostXsave> = OnceLock::new();
        HOST.get_or_init(|| Self::detect(usize::MAX))
    }

    /// The host's layout without the components that end above `cap` bytes: an image
    /// that fits a buffer of `cap` bytes, still a valid signal frame by Linux's rules.
    pub fn detect(cap: usize) -> Self {
        use core::arch::x86_64::{__cpuid, __cpuid_count};
        let mxcsr_mask = host_mxcsr_mask();
        // CPUID.1:ECX.OSXSAVE
        if __cpuid(1).ecx & (1 << 27) == 0 {
            return Self {
                size: FpState::FXSAVE_SIZE,
                user_mask: XFEATURE_MASK_FPSSE,
                guest_mask: XFEATURE_MASK_FPSSE,
                mxcsr_mask,
                components: Vec::new(),
            };
        }
        // SAFETY: CPUID.1:ECX.OSXSAVE was verified non-zero above.
        let mut user_mask = unsafe { read_xcr0() } & !XFEATURE_MASK_XTILE_DATA;
        let mut size = XSTATE_MIN_SIZE;
        let mut components = Vec::new();
        for i in 2..63 {
            let bit = 1u64 << i;
            if user_mask & bit == 0 {
                continue;
            }
            let leaf = __cpuid_count(0xd, i);
            let (len, offset) = (leaf.eax as usize, leaf.ebx as usize);
            if offset + len > cap {
                user_mask &= !bit;
                continue;
            }
            size = size.max(offset + len);
            components.push(Component { bit, offset, len });
        }
        let guest_mask = user_mask & XFEATURE_MASK_VECTOR;
        Self {
            size,
            user_mask,
            guest_mask,
            mxcsr_mask,
            components,
        }
    }

    /// Legacy 512-byte FXSAVE-only layout (no XSAVE header or extended components).
    pub fn fxsave_only() -> Self {
        Self {
            size: FpState::FXSAVE_SIZE,
            user_mask: XFEATURE_MASK_FPSSE,
            guest_mask: XFEATURE_MASK_FPSSE,
            mxcsr_mask: host_mxcsr_mask(),
            components: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(size: usize, user_mask: u64) -> Self {
        Self {
            size,
            user_mask,
            guest_mask: user_mask & XFEATURE_MASK_VECTOR,
            mxcsr_mask: FpState::FALLBACK_MXCSR_MASK,
            components: Vec::new(),
        }
    }

    /// Host XSAVE layout constrained to `allowed_mask` and fitting within `cap` bytes.
    ///
    /// Enforces architectural XCR0 dependencies (`FPSSE` always enabled when XSAVE is
    /// active; AVX-512 bits `5|6|7` require all three bits and `YMM`). Returns
    /// [`Self::fxsave_only`] when the host lacks `OSXSAVE`.
    pub fn with_mask(allowed_mask: u64, cap: usize) -> Self {
        let host = Self::detect(cap);
        if !host.has_header() {
            return Self::fxsave_only();
        }
        let mut mask = (host.user_mask & allowed_mask) | XFEATURE_MASK_FPSSE;
        if (mask & XFEATURE_MASK_YMM) == 0 || (mask & XFEATURE_MASK_AVX512) != XFEATURE_MASK_AVX512
        {
            mask &= !XFEATURE_MASK_AVX512;
        }
        let mut size = XSTATE_MIN_SIZE;
        let mut components = Vec::new();
        for c in host.components {
            if mask & c.bit != 0 {
                size = size.max(c.offset + c.len);
                components.push(c);
            }
        }
        let guest_mask = mask & XFEATURE_MASK_VECTOR;
        Self {
            size,
            user_mask: mask,
            guest_mask,
            mxcsr_mask: host.mxcsr_mask,
            components,
        }
    }

    /// Return the `(offset, len)` of XSAVE component `bit` (if present in this layout).
    pub fn component_range(&self, bit: u64) -> Option<(usize, usize)> {
        self.components
            .iter()
            .find(|c| c.bit == bit)
            .map(|c| (c.offset, c.len))
    }

    pub fn layout(&self) -> FpStateLayout {
        if self.has_header() {
            xsave_fp_layout(self.size as u32, self.user_mask)
        } else {
            FXSAVE_FP_LAYOUT
        }
    }

    pub fn has_header(&self) -> bool {
        self.size >= XSTATE_MIN_SIZE
    }

    /// The image of a task that has not touched FP state.
    pub fn init_image(&self) -> Vec<u8> {
        let mut src = vec![0u8; self.size];
        src[MXCSR_OFFSET..MXCSR_OFFSET + 4].copy_from_slice(&FpState::DEFAULT_MXCSR.to_le_bytes());
        let mut out = vec![0u8; self.size];
        self.filter(&src, 0, &mut out);
        if !self.has_header() {
            out[..FXSAVE_REGS_SIZE]
                .copy_from_slice(&FpState::default_user().to_le_bytes()[..FXSAVE_REGS_SIZE]);
            out[MXCSR_MASK_OFFSET..MXCSR_MASK_OFFSET + 4]
                .copy_from_slice(&self.mxcsr_mask.to_le_bytes());
        }
        out
    }

    /// Write into `dst[..size]` the image holding the components of `src[..size]` that
    /// both `mask` and `src`'s `xstate_bv` name, and nothing else: every other component
    /// is in its initial configuration and every byte outside a component is zero.
    /// `MXCSR` is always taken (XRSTOR loads it whatever `xstate_bv` says), clamped.
    pub fn filter(&self, src: &[u8], mask: u64, dst: &mut [u8]) {
        let (src, dst) = (&src[..self.size], &mut dst[..self.size]);
        dst.fill(0);
        let xstate_bv = if self.has_header() {
            read_u64(src, XSAVE_XSTATE_BV_OFFSET) & mask & self.user_mask
        } else {
            XFEATURE_MASK_FPSSE
        };
        if xstate_bv & XFEATURE_MASK_FP != 0 {
            dst[..MXCSR_OFFSET].copy_from_slice(&src[..MXCSR_OFFSET]);
            dst[32..XMM_OFFSET].copy_from_slice(&src[32..XMM_OFFSET]);
        } else {
            dst[..2].copy_from_slice(&FpState::DEFAULT_FCW.to_le_bytes());
        }
        let mxcsr = read_u32(src, MXCSR_OFFSET) & self.mxcsr_mask;
        dst[MXCSR_OFFSET..MXCSR_OFFSET + 4].copy_from_slice(&mxcsr.to_le_bytes());
        dst[MXCSR_MASK_OFFSET..MXCSR_MASK_OFFSET + 4]
            .copy_from_slice(&self.mxcsr_mask.to_le_bytes());
        if xstate_bv & XFEATURE_MASK_SSE != 0 {
            dst[XMM_OFFSET..FXSAVE_REGS_SIZE].copy_from_slice(&src[XMM_OFFSET..FXSAVE_REGS_SIZE]);
        }
        for c in &self.components {
            if xstate_bv & c.bit != 0 {
                dst[c.offset..c.offset + c.len].copy_from_slice(&src[c.offset..c.offset + c.len]);
            }
        }
        if self.has_header() {
            // x87 and SSE always present (in their initial values when absent), as Linux
            // writes them into a signal frame.
            dst[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
                .copy_from_slice(&(xstate_bv | XFEATURE_MASK_FPSSE).to_le_bytes());
        }
    }

    /// The `(offset, len)` byte ranges of an image that hold `guest_mask` registers:
    /// `fcw..xmm15`, then each run of adjacent `guest_mask` components. Unused entries
    /// are `(0, 0)`. Never covers `_fpx_sw_bytes` (464..512) or the header (512..576).
    pub fn guest_ranges(&self) -> [[u32; 2]; 6] {
        let mut out = [[0u32; 2]; 6];
        out[0] = [0, FXSAVE_REGS_SIZE as u32];
        let mut n = 0;
        for c in self
            .components
            .iter()
            .filter(|c| self.guest_mask & c.bit != 0)
        {
            let (off, len) = (c.offset as u32, c.len as u32);
            if n > 0 && out[n][0] + out[n][1] == off {
                out[n][1] += len;
            } else {
                n += 1;
                out[n] = [off, len];
            }
        }
        out
    }

    /// Carry the components outside `guest_mask` (bits and bytes) from `host`, an image
    /// just read from the thread, over to `image`, which is about to be loaded into it.
    pub fn keep_host_components(&self, host: &[u8], image: &mut [u8]) {
        if !self.has_header() {
            return;
        }
        let keep = read_u64(host, XSAVE_XSTATE_BV_OFFSET) & self.user_mask & !self.guest_mask;
        for c in &self.components {
            if keep & c.bit != 0 {
                image[c.offset..c.offset + c.len]
                    .copy_from_slice(&host[c.offset..c.offset + c.len]);
            }
        }
        let xstate_bv = read_u64(image, XSAVE_XSTATE_BV_OFFSET) & self.guest_mask | keep;
        image[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
            .copy_from_slice(&xstate_bv.to_le_bytes());
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

/// Read `XCR0` via `xgetbv(0)`.
///
/// # Safety
/// Caller must have verified `CPUID(1).ECX[27]` (`OSXSAVE`) is set so
/// `xgetbv` is permitted at Ring 3 without raising `#UD`.
#[inline]
pub(crate) unsafe fn read_xcr0() -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: Caller verified `CPUID.1:ECX.OSXSAVE` is set; `xgetbv` with
    // `ecx = 0` only reads `XCR0` into `edx:eax` and touches no memory or flags.
    unsafe {
        core::arch::asm!(
            "xgetbv",
            in("ecx") 0u32,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack, preserves_flags)
        );
    }
    u64::from(hi) << 32 | u64::from(lo)
}

/// The host's `MXCSR_MASK`, so no image can make `XRSTOR` or `FXRSTOR` fault on `MXCSR`.
fn host_mxcsr_mask() -> u32 {
    #[repr(C, align(16))]
    struct FxBuf([u8; 512]);
    let mut buf = FxBuf([0u8; 512]);
    // SAFETY: `buf` is 16-byte aligned and 512 bytes long, matching `fxsave64`.
    unsafe {
        core::arch::asm!(
            "fxsave64 [{}]",
            in(reg) buf.0.as_mut_ptr(),
            options(nostack, preserves_flags)
        );
    }
    match read_u32(&buf.0, MXCSR_MASK_OFFSET) {
        0 => FpState::FALLBACK_MXCSR_MASK,
        mask => mask,
    }
}

#[cfg(test)]
#[path = "xsave_test.rs"]
mod tests;
