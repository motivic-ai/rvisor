//! x86-64 floating-point, FXSAVE, and XSAVE state definitions and image builders.

use crate::FpStateLayout;
use crate::le::{read_u16_le, read_u32_le, read_u64_le};

/// Magic placed in `FpxSwBytes::magic1` to mark an xstate-format signal FP frame (`"FPXS"`).
pub const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
/// Trailing 32-bit sentinel at `fpstate + xstate_size` (`"FPXE"`).
pub const FP_XSTATE_MAGIC2: u32 = 0x4650_5845;
/// Byte size of `FP_XSTATE_MAGIC2`.
pub const FP_XSTATE_MAGIC2_SIZE: usize = 4;
/// Byte size of the mandatory 64-byte XSAVE header (`struct _header`) at bytes `512..576`
/// of `struct _xstate`.
pub const XSTATE_HEADER_SIZE: usize = 64;
/// Byte offset of `struct _fpx_sw_bytes` inside the 512-byte FXSAVE area.
pub const FP_SW_FRAME_OFFSET: usize = 464;
/// Required alignment of `_fpstate` on the x86-64 signal stack (64 bytes for XSAVE compatibility).
pub const FP_STATE_ALIGN: u64 = 64;

/// XSTATE component bitmap bits (`arch/x86/include/asm/fpu/types.h`).
pub const XFEATURE_MASK_FP: u64 = 1 << 0;
pub const XFEATURE_MASK_SSE: u64 = 1 << 1;
pub const XFEATURE_MASK_FPSSE: u64 = XFEATURE_MASK_FP | XFEATURE_MASK_SSE;
/// AVX 256-bit upper YMM register state (`XCR0` bit 2).
pub const XFEATURE_MASK_YMM: u64 = 1 << 2;
/// AVX-512 opmask registers `k0..=k7` (`XCR0` bit 5).
pub const XFEATURE_MASK_OPMASK: u64 = 1 << 5;
/// AVX-512 upper 256 bits of `zmm0..=zmm15` (`XCR0` bit 6).
pub const XFEATURE_MASK_ZMM_HI256: u64 = 1 << 6;
/// AVX-512 registers `zmm16..=zmm31` (`XCR0` bit 7).
pub const XFEATURE_MASK_HI16_ZMM: u64 = 1 << 7;
/// Combined AVX-512 `XCR0` component bits (`OPMASK | ZMM_HI256 | HI16_ZMM`).
pub const XFEATURE_MASK_AVX512: u64 =
    XFEATURE_MASK_OPMASK | XFEATURE_MASK_ZMM_HI256 | XFEATURE_MASK_HI16_ZMM;
pub const XFEATURE_MASK_PKRU: u64 = 1 << 9;
/// APX extended general registers `r16..r31`.
pub const XFEATURE_MASK_APX: u64 = 1 << 19;
/// The register state a guest may load into a host thread: x87, SSE, AVX, AVX-512 and
/// APX. PKRU, AMX, CET and anything newer are never taken from guest data.
pub const XFEATURE_MASK_VECTOR: u64 = XFEATURE_MASK_FPSSE
    | XFEATURE_MASK_YMM
    | XFEATURE_MASK_OPMASK
    | XFEATURE_MASK_ZMM_HI256
    | XFEATURE_MASK_HI16_ZMM
    | XFEATURE_MASK_APX;
/// Byte offset of `xstate_bv` in a standard-format XSAVE image (first word of the header).
pub const XSAVE_XSTATE_BV_OFFSET: usize = 512;
/// Bytes of the FXSAVE area that hold registers (`fcw` through `xmm15`); `416..512` is reserved.
pub const FXSAVE_REGS_SIZE: usize = 416;

/// Linux x86-64 `struct _header` (`xstate_hdr`, 64 bytes at offset 512 of `struct _xstate`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct XstateHeader {
    pub xfeatures: u64,
    /// Compacted-format bitmap (`xcomp_bv`; must be zero in standard signal frames).
    pub xcomp_bv: u64,
    pub reserved: [u64; 6],
}

impl XstateHeader {
    pub const SIZE: usize = XSTATE_HEADER_SIZE;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.xfeatures.to_le_bytes());
        out[8..16].copy_from_slice(&self.xcomp_bv.to_le_bytes());
        for (i, &w) in self.reserved.iter().enumerate() {
            let off = 16 + i * 8;
            out[off..off + 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let mut reserved = [0u64; 6];
        for (i, slot) in reserved.iter_mut().enumerate() {
            *slot = read_u64_le(bytes, 16 + i * 8);
        }
        Self {
            xfeatures: read_u64_le(bytes, 0),
            xcomp_bv: read_u64_le(bytes, 8),
            reserved,
        }
    }
}

/// Linux `struct _fpx_sw_bytes` stored at bytes `464..512` of `_fpstate` in a signal frame (48 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct FpxSwBytes {
    pub magic1: u32,
    pub extended_size: u32,
    pub xfeatures: u64,
    pub xstate_size: u32,
    pub padding: [u32; 7],
}

impl FpxSwBytes {
    pub const SIZE: usize = 48;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.magic1.to_le_bytes());
        out[4..8].copy_from_slice(&self.extended_size.to_le_bytes());
        out[8..16].copy_from_slice(&self.xfeatures.to_le_bytes());
        out[16..20].copy_from_slice(&self.xstate_size.to_le_bytes());
        for (i, &w) in self.padding.iter().enumerate() {
            let off = 20 + i * 4;
            out[off..off + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let mut padding = [0u32; 7];
        for (i, slot) in padding.iter_mut().enumerate() {
            *slot = read_u32_le(bytes, 20 + i * 4);
        }
        Self {
            magic1: read_u32_le(bytes, 0),
            extended_size: read_u32_le(bytes, 4),
            xfeatures: read_u64_le(bytes, 8),
            xstate_size: read_u32_le(bytes, 16),
            padding,
        }
    }
}

/// x86-64 512-byte FXSAVE area matching Linux `struct user_fpregs_struct` / `NT_PRFPREG`.
///
/// 16-byte aligned with explicit `_reserved` and `sw_reserved` fields so there
/// are zero implicit padding bytes for deterministic snapshot hashing.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C, align(16))]
pub struct FpState {
    /// x87 FPU Control Word (`FCW` / `cwd`). Default user value: `0x037f`.
    pub fcw: u16,
    /// x87 FPU Status Word (`FSW` / `swd`).
    pub fsw: u16,
    /// Abridged x87 FPU Tag Word (`FTW` / `twd`).
    pub ftw: u16,
    /// x87 FPU Last Instruction Opcode (`FOP`).
    pub fop: u16,
    /// x87 FPU Instruction Pointer (`RIP`).
    pub rip: u64,
    /// x87 FPU Data Pointer (`RDP`).
    pub rdp: u64,
    /// SSE MXCSR control/status register. Default user value: `0x1f80`.
    pub mxcsr: u32,
    /// Supported MXCSR bit mask (`MXCSR_MASK`). Default user value: `0xffff`.
    pub mxcsr_mask: u32,
    /// 8 × 128-bit x87/MMX register slots (`st0..=st7`).
    pub st_space: [[u64; 2]; 8],
    /// 16 × 128-bit SSE XMM registers (`xmm0..=xmm15`).
    pub xmm_space: [[u64; 2]; 16],
    /// Hardware reserved area (`bytes 416..464`; must stay zero).
    pub _reserved: [u32; 12],
    /// Software reserved area (`bytes 464..512`, `_fpx_sw_bytes` in signal frames; zero here).
    pub sw_reserved: [u32; 12],
}

impl FpState {
    pub const FXSAVE_SIZE: usize = 512;
    pub const DEFAULT_FCW: u16 = 0x037f;
    pub const DEFAULT_MXCSR: u32 = 0x1f80;
    pub const DEFAULT_MXCSR_MASK: u32 = 0xffff;
    /// Intel SDM fallback `MXCSR_MASK` when hardware reports 0 (`0x0000_ffbf`).
    pub const FALLBACK_MXCSR_MASK: u32 = 0xffbf;

    /// Construct the architectural initial x86-64 user-mode FPU/SSE state
    /// (`fcw = 0x037f`, `mxcsr = 0x1f80`, `mxcsr_mask = 0xffff`).
    pub const fn default_user() -> Self {
        Self {
            fcw: Self::DEFAULT_FCW,
            fsw: 0,
            ftw: 0,
            fop: 0,
            rip: 0,
            rdp: 0,
            mxcsr: Self::DEFAULT_MXCSR,
            mxcsr_mask: Self::DEFAULT_MXCSR_MASK,
            st_space: [[0; 2]; 8],
            xmm_space: [[0; 2]; 16],
            _reserved: [0; 12],
            sw_reserved: [0; 12],
        }
    }

    /// Mask reserved upper bits in `mxcsr` against the trusted `host_mxcsr_mask`
    /// so `FXRSTOR`/`XRSTOR` cannot `#GP`, ignoring untrusted guest-supplied `mxcsr_mask`.
    ///
    /// Upper bits `16..=31` of MXCSR are architecturally reserved on x86-64 and
    /// always stripped; if `host_mxcsr_mask` is 0, Intel SDM Vol. 1 §11.6.6
    /// specifies `0x0000_ffbf` as the effective mask.
    pub fn sanitize_mxcsr_with_mask(&mut self, host_mxcsr_mask: u32) {
        let effective = if host_mxcsr_mask == 0 {
            Self::FALLBACK_MXCSR_MASK
        } else {
            host_mxcsr_mask & Self::DEFAULT_MXCSR_MASK
        };
        self.mxcsr &= effective;
        self.mxcsr_mask = effective;
    }

    /// Mask reserved bits in `mxcsr` using [`Self::DEFAULT_MXCSR_MASK`] without
    /// trusting the guest-supplied `self.mxcsr_mask`.
    pub fn sanitize_mxcsr(&mut self) {
        self.sanitize_mxcsr_with_mask(Self::DEFAULT_MXCSR_MASK);
    }

    pub fn to_le_bytes(&self) -> [u8; Self::FXSAVE_SIZE] {
        let mut out = [0u8; Self::FXSAVE_SIZE];
        out[0..2].copy_from_slice(&self.fcw.to_le_bytes());
        out[2..4].copy_from_slice(&self.fsw.to_le_bytes());
        out[4..6].copy_from_slice(&self.ftw.to_le_bytes());
        out[6..8].copy_from_slice(&self.fop.to_le_bytes());
        out[8..16].copy_from_slice(&self.rip.to_le_bytes());
        out[16..24].copy_from_slice(&self.rdp.to_le_bytes());
        out[24..28].copy_from_slice(&self.mxcsr.to_le_bytes());
        out[28..32].copy_from_slice(&self.mxcsr_mask.to_le_bytes());
        for (i, reg) in self.st_space.iter().enumerate() {
            let off = 32 + i * 16;
            out[off..off + 8].copy_from_slice(&reg[0].to_le_bytes());
            out[off + 8..off + 16].copy_from_slice(&reg[1].to_le_bytes());
        }
        for (i, reg) in self.xmm_space.iter().enumerate() {
            let off = 160 + i * 16;
            out[off..off + 8].copy_from_slice(&reg[0].to_le_bytes());
            out[off + 8..off + 16].copy_from_slice(&reg[1].to_le_bytes());
        }
        for (i, &w) in self._reserved.iter().enumerate() {
            let off = 416 + i * 4;
            out[off..off + 4].copy_from_slice(&w.to_le_bytes());
        }
        for (i, &w) in self.sw_reserved.iter().enumerate() {
            let off = 464 + i * 4;
            out[off..off + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::FXSAVE_SIZE]) -> Self {
        let mut st_space = [[0u64; 2]; 8];
        for (i, reg) in st_space.iter_mut().enumerate() {
            let off = 32 + i * 16;
            reg[0] = read_u64_le(bytes, off);
            reg[1] = read_u64_le(bytes, off + 8);
        }
        let mut xmm_space = [[0u64; 2]; 16];
        for (i, reg) in xmm_space.iter_mut().enumerate() {
            let off = 160 + i * 16;
            reg[0] = read_u64_le(bytes, off);
            reg[1] = read_u64_le(bytes, off + 8);
        }
        let mut _reserved = [0u32; 12];
        for (i, slot) in _reserved.iter_mut().enumerate() {
            *slot = read_u32_le(bytes, 416 + i * 4);
        }
        let mut sw_reserved = [0u32; 12];
        for (i, slot) in sw_reserved.iter_mut().enumerate() {
            *slot = read_u32_le(bytes, 464 + i * 4);
        }
        Self {
            fcw: read_u16_le(bytes, 0),
            fsw: read_u16_le(bytes, 2),
            ftw: read_u16_le(bytes, 4),
            fop: read_u16_le(bytes, 6),
            rip: read_u64_le(bytes, 8),
            rdp: read_u64_le(bytes, 16),
            mxcsr: read_u32_le(bytes, 24),
            mxcsr_mask: read_u32_le(bytes, 28),
            st_space,
            xmm_space,
            _reserved,
            sw_reserved,
        }
    }
}

/// Default x86-64 baseline FP/SSE state layout (512-byte FXSAVE area, 16-byte aligned).
pub const FXSAVE_FP_LAYOUT: FpStateLayout = FpStateLayout {
    size: FpState::FXSAVE_SIZE as u32,
    align: 16,
    feature_mask: XFEATURE_MASK_FPSSE,
};

/// Default x86-64 FP/SIMD state layout (512-byte FXSAVE area), matching `arm64::DEFAULT_FP_LAYOUT`.
pub const DEFAULT_FP_LAYOUT: FpStateLayout = FXSAVE_FP_LAYOUT;

/// Build an x86-64 XSAVE state layout descriptor (64-byte aligned, host-dependent size and XCR0 mask).
pub const fn xsave_fp_layout(size: u32, xcr0: u64) -> FpStateLayout {
    FpStateLayout {
        size,
        align: FP_STATE_ALIGN as u32,
        feature_mask: xcr0,
    }
}

/// Minimum `xstate_size` for an xstate-format `_fpstate` (`FXSAVE` 512B + `XstateHeader` 64B = 576 bytes).
pub const XSTATE_MIN_SIZE: usize = FpState::FXSAVE_SIZE + XSTATE_HEADER_SIZE;

/// Total size of the baseline xstate signal FP frame (`struct _xstate` + `FP_XSTATE_MAGIC2`):
/// 512 (FXSAVE) + 64 (`xstate_hdr`) + 4 (`FP_XSTATE_MAGIC2`) = 580 bytes.
pub const FPSTATE_TOTAL_SIZE: usize = XSTATE_MIN_SIZE + FP_XSTATE_MAGIC2_SIZE;

/// `xstate_size` of the `_fpstate` a signal frame carries for a platform whose FP state
/// has `layout`: the whole image for an XSAVE layout, the 576-byte baseline for FXSAVE.
pub const fn sigframe_xstate_size(layout: FpStateLayout) -> usize {
    if layout.size as usize > XSTATE_MIN_SIZE {
        layout.size as usize
    } else {
        XSTATE_MIN_SIZE
    }
}

/// A standard-format XSAVE image of `size` bytes (at least [`XSTATE_MIN_SIZE`]) for
/// `Platform::set_fp_state`: x87 and SSE from `fx`, every other component from `ext` (an
/// image of the same layout) or in its initial configuration when `ext` is `None`.
pub fn xsave_image(fx: &FpState, ext: Option<&[u8]>, size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size.max(XSTATE_MIN_SIZE)];
    let mut xstate_bv = XFEATURE_MASK_FPSSE;
    if let Some(ext) = ext.filter(|e| e.len() >= XSTATE_MIN_SIZE) {
        let end = ext.len().min(out.len());
        out[XSTATE_MIN_SIZE..end].copy_from_slice(&ext[XSTATE_MIN_SIZE..end]);
        xstate_bv |= read_u64_le(ext, XSAVE_XSTATE_BV_OFFSET);
    }
    out[..FXSAVE_REGS_SIZE].copy_from_slice(&fx.to_le_bytes()[..FXSAVE_REGS_SIZE]);
    out[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
        .copy_from_slice(&xstate_bv.to_le_bytes());
    out
}

/// The XSAVE image `rt_sigreturn` loads for a guest `_fpstate` (`fpstate`, `None` when
/// `uc_mcontext.fpstate` is null) that [`super::parse_rt_sigframe_split`] accepted and reduced to
/// `fx`, on a platform whose FP state has `layout`.
///
/// As Linux does: an `_fpstate` without `FP_XSTATE_MAGIC1`, or one larger than this
/// host's (`xstate_size > layout.size`, a frame from a host with more state), restores
/// x87 and SSE only and initialises the rest; otherwise the components named by both the
/// frame's `xstate_bv` and its `_fpx_sw_bytes.xfeatures` are restored and the rest
/// initialised. Bits `layout.feature_mask` lacks are dropped rather than faulting.
/// Two differences from Linux, neither visible to a well-formed frame: x87 and SSE whose
/// header bits are clear are initialised even on the x87/SSE-only path, and the part of
/// a component past a smaller frame's `xstate_size` loads as zero rather than from the
/// bytes after the frame.
pub fn xsave_image_from_sigframe(
    fpstate: Option<&[u8]>,
    fx: &FpState,
    layout: FpStateLayout,
) -> Vec<u8> {
    let size = layout.size as usize;
    let frame = fpstate
        .filter(|f| f.len() >= XSTATE_MIN_SIZE)
        .and_then(|f| {
            let sw_arr: &[u8; FpxSwBytes::SIZE] = f[FP_SW_FRAME_OFFSET..FpState::FXSAVE_SIZE]
                .try_into()
                .unwrap();
            let sw = FpxSwBytes::from_le_bytes(sw_arr);
            let xstate_size = sw.xstate_size as usize;
            (sw.magic1 == FP_XSTATE_MAGIC1
                && (XSTATE_MIN_SIZE..=size.min(f.len())).contains(&xstate_size))
            .then(|| (&f[..xstate_size], sw.xfeatures & layout.feature_mask))
        });
    let mut out = xsave_image(fx, frame.map(|(f, _)| f), size);
    if let Some((f, restore)) = frame {
        let xstate_bv = read_u64_le(f, XSAVE_XSTATE_BV_OFFSET) & restore | XFEATURE_MASK_FPSSE;
        out[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
            .copy_from_slice(&xstate_bv.to_le_bytes());
    }
    out
}
