//! KVM CPUID probing, masking, and XSAVE layout detection for x86-64 vCPUs.
//!
//! Queries `KVM_GET_SUPPORTED_CPUID`, intersects host and KVM XSAVE capabilities,
//! and constructs per-vCPU CPUID tables with dependent-feature sweeping.

use core::ffi::c_long;
use std::os::fd::RawFd;

use rvisor_kernel_arch::x86_64::{
    CpuFeatures, XFEATURE_MASK_FPSSE, XFEATURE_MASK_HI16_ZMM, XFEATURE_MASK_OPMASK,
    XFEATURE_MASK_YMM, XFEATURE_MASK_ZMM_HI256, XSTATE_MIN_SIZE,
};
use rvisor_kernel_core::PlatformError;

use crate::xsave::HostXsave;

use super::super::sys::{E2BIG, errno_to_platform_error, kvm_ioctl};
use super::uapi::{KVM_GET_SUPPORTED_CPUID, KVM_SET_CPUID2, KVM_XSAVE_MAX_SIZE, KvmCpuidEntry2};

// CPUID feature bits.
const CPUID_LEAF1_ECX_FMA: u32 = 1 << 12;
const CPUID_LEAF1_ECX_XSAVE: u32 = 1 << 26;
const CPUID_LEAF1_ECX_OSXSAVE: u32 = 1 << 27;
const CPUID_LEAF1_ECX_AVX: u32 = 1 << 28;
const CPUID_LEAF1_ECX_F16C: u32 = 1 << 29;
/// Leaf 1 ECX bits dependent on AVX (`XFEATURE_MASK_YMM`).
const CPUID_LEAF1_ECX_AVX_DEPS: u32 =
    CPUID_LEAF1_ECX_FMA | CPUID_LEAF1_ECX_AVX | CPUID_LEAF1_ECX_F16C;

const CPUID_LEAF7_EBX_FSGSBASE: u32 = 1 << 0;
const CPUID_LEAF7_EBX_AVX2: u32 = 1 << 5;
const CPUID_LEAF7_EBX_MPX: u32 = 1 << 14;
const CPUID_LEAF7_EBX_AVX512F: u32 = 1 << 16;
/// Leaf 7 subleaf 0 EBX bits always hidden from KVM guests (FSGSBASE, MPX).
const CPUID_LEAF7_EBX_ALWAYS_STRIP: u32 = CPUID_LEAF7_EBX_FSGSBASE | CPUID_LEAF7_EBX_MPX;
/// Leaf 7 subleaf 0 EBX bits requiring AVX (`XFEATURE_MASK_YMM`).
const CPUID_LEAF7_EBX_AVX_DEPS: u32 = CPUID_LEAF7_EBX_AVX2;
/// Leaf 7 subleaf 0 EBX bits requiring AVX-512 (`XFEATURE_MASK_AVX512`):
/// AVX512F/DQ/IFMA/PF/ER/CD/BW/VL.
const CPUID_LEAF7_EBX_AVX512_DEPS: u32 =
    (1 << 16) | (1 << 17) | (1 << 21) | (1 << 26) | (1 << 27) | (1 << 28) | (1 << 30) | (1 << 31);

/// Leaf 7 subleaf 0 ECX bits always hidden from KVM guests (PKU, OSPKE).
const CPUID_LEAF7_ECX_ALWAYS_STRIP: u32 = (1 << 3) | (1 << 4);
/// Leaf 7 subleaf 0 ECX bits requiring AVX (VAES, VPCLMULQDQ).
const CPUID_LEAF7_ECX_AVX_DEPS: u32 = (1 << 9) | (1 << 10);
/// Leaf 7 subleaf 0 ECX bits requiring AVX-512 (AVX512_VBMI/VBMI2/VNNI/BITALG/VPOPCNTDQ).
const CPUID_LEAF7_ECX_AVX512_DEPS: u32 = (1 << 1) | (1 << 6) | (1 << 11) | (1 << 12) | (1 << 14);

/// Leaf 7 subleaf 0 EDX bits always hidden from KVM guests (AMX_BF16/TILE/INT8).
const CPUID_LEAF7_EDX_ALWAYS_STRIP: u32 = (1 << 22) | (1 << 24) | (1 << 25);
/// Leaf 7 subleaf 0 EDX bits requiring AVX-512 (AVX512_4VNNIW/4FMAPS/VP2INTERSECT/FP16).
const CPUID_LEAF7_EDX_AVX512_DEPS: u32 = (1 << 2) | (1 << 3) | (1 << 8) | (1 << 23);

/// Leaf 7 subleaf 1 EAX bits always hidden from KVM guests (AMX_FP16).
const CPUID_LEAF7_1_EAX_ALWAYS_STRIP: u32 = 1 << 21;
/// Leaf 7 subleaf 1 EAX bits requiring AVX (AVX_VNNI, AVX_IFMA).
const CPUID_LEAF7_1_EAX_AVX_DEPS: u32 = (1 << 4) | (1 << 23);
/// Leaf 7 subleaf 1 EAX bits requiring AVX-512 (AVX512_BF16).
const CPUID_LEAF7_1_EAX_AVX512_DEPS: u32 = 1 << 5;

/// Leaf 7 subleaf 1 EDX bits always hidden from KVM guests (AMX_COMPLEX, AVX10, APX_F).
const CPUID_LEAF7_1_EDX_ALWAYS_STRIP: u32 = (1 << 8) | (1 << 19) | (1 << 21);
/// Leaf 7 subleaf 1 EDX bits requiring AVX (AVX_VNNI_INT8, AVX_NE_CONVERT, AVX_VNNI_INT16).
const CPUID_LEAF7_1_EDX_AVX_DEPS: u32 = (1 << 4) | (1 << 5) | (1 << 10);

/// Extended leaf `0x8000_0001` ECX bits requiring AVX (AMD XOP, FMA4).
const CPUID_EXT1_ECX_AVX_DEPS: u32 = (1 << 11) | (1 << 16);

/// Architectural AVX-512 XCR0 component triplet (`opmask | ZMM_Hi256 | Hi16_ZMM`).
const XFEATURE_MASK_AVX512: u64 =
    XFEATURE_MASK_OPMASK | XFEATURE_MASK_ZMM_HI256 | XFEATURE_MASK_HI16_ZMM;
/// XCR0 vector components exposed to KVM guests (x87, SSE, AVX, AVX-512).
const KVM_VECTOR_XCR0: u64 = XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512;

/// Mandatory architectural leaf 1 EDX bits required for 64-bit Long Mode + SSE2.
const REQUIRED_LEAF1_EDX: u32 = (1 << 0)  // FPU
    | (1 << 4)  // TSC
    | (1 << 5)  // MSR
    | (1 << 6)  // PAE
    | (1 << 8)  // CX8
    | (1 << 15) // CMOV
    | (1 << 23) // MMX
    | (1 << 24) // FXSR
    | (1 << 25) // SSE
    | (1 << 26); // SSE2

/// Mandatory architectural extended leaf `0x8000_0001` EDX bits required for
/// 64-bit Long Mode + `SYSCALL` + `NX`.
const REQUIRED_EXT1_EDX: u32 = (1 << 11) // SYSCALL
    | (1 << 20) // NX
    | (1 << 29); // LM

// ---------------------------------------------------------------------------
// KVM CPUID helpers
// ---------------------------------------------------------------------------

pub(super) fn query_supported_cpuid(kvm_fd: RawFd) -> Result<Vec<KvmCpuidEntry2>, PlatformError> {
    let mut cap = 256usize;
    loop {
        // Header is 8 bytes (`u32 nent`, `u32 padding`), followed by `cap` entries of 40 bytes (5 u64s).
        let mut buf = vec![0u64; 1 + cap * 5];
        buf[0] = cap as u64; // low 32 bits = nent, high 32 bits = padding (0)
        match kvm_ioctl(kvm_fd, KVM_GET_SUPPORTED_CPUID, buf.as_mut_ptr() as c_long) {
            Ok(_) => {
                let nent = ((buf[0] as u32) as usize).min(cap);
                let mut entries = Vec::with_capacity(nent);
                let entries_ptr =
                    // SAFETY: `buf` has 1 header u64 followed by `cap >= nent` 40-byte entries.
                    unsafe { buf.as_ptr().add(1).cast::<KvmCpuidEntry2>() };
                for i in 0..nent {
                    // SAFETY: `i < nent <= cap`.
                    entries.push(unsafe { core::ptr::read(entries_ptr.add(i)) });
                }
                return Ok(entries);
            }
            Err(E2BIG) if cap < 4096 => {
                cap *= 2;
            }
            Err(err) => return Err(errno_to_platform_error(err)),
        }
    }
}

pub(super) fn set_vcpu_cpuid(
    vcpu_fd: RawFd,
    entries: &[KvmCpuidEntry2],
) -> Result<(), PlatformError> {
    let nent = entries.len();
    let mut buf = vec![0u64; 1 + nent * 5];
    buf[0] = nent as u64;
    if nent > 0 {
        // SAFETY: `buf` has space for `nent` `KvmCpuidEntry2` entries immediately after header u64.
        unsafe {
            let dst = buf.as_mut_ptr().add(1).cast::<KvmCpuidEntry2>();
            core::ptr::copy_nonoverlapping(entries.as_ptr(), dst, nent);
        }
    }
    kvm_ioctl(vcpu_fd, KVM_SET_CPUID2, buf.as_ptr() as c_long).map_err(errno_to_platform_error)?;
    Ok(())
}

/// Compute the platform-wide KVM XSAVE layout from host CPUID, `KVM_CAP_XSAVE` /
/// `KVM_CAP_XCRS`, and `KVM_GET_SUPPORTED_CPUID`.
///
/// Intersects host `XCR0`, KVM leaf `0xD.0`, and [`KVM_VECTOR_XCR0`] (x87, SSE, AVX,
/// AVX-512), verifies every retained component's `(offset, len)` matches KVM leaf
/// `0xD` subleaves and fits within [`KVM_XSAVE_MAX_SIZE`], and enforces the
/// architectural AVX-512 all-or-nothing rule.
pub(super) fn detect_kvm_xsave(
    has_xsave: bool,
    has_xcrs: bool,
    supported: &[KvmCpuidEntry2],
) -> HostXsave {
    if !has_xsave || !has_xcrs {
        return HostXsave::fxsave_only();
    }
    let has_cpuid_xsave = supported
        .iter()
        .any(|e| e.function == 0x0000_0001 && (e.ecx & CPUID_LEAF1_ECX_XSAVE) != 0);
    if !has_cpuid_xsave {
        return HostXsave::fxsave_only();
    }
    let has_cpuid_avx = supported
        .iter()
        .any(|e| e.function == 0x0000_0001 && (e.ecx & CPUID_LEAF1_ECX_AVX) != 0);
    let has_cpuid_avx512f = supported.iter().any(|e| {
        e.function == 0x0000_0007 && e.index == 0 && (e.ebx & CPUID_LEAF7_EBX_AVX512F) != 0
    });
    let supported_xcr0 = supported
        .iter()
        .find(|e| e.function == 0x0000_000d && e.index == 0)
        .map(|e| (e.eax as u64) | ((e.edx as u64) << 32))
        .unwrap_or(0);
    let host = HostXsave::detect(KVM_XSAVE_MAX_SIZE);
    if !host.has_header() {
        return HostXsave::fxsave_only();
    }
    let mut allowed = (supported_xcr0 & KVM_VECTOR_XCR0) | XFEATURE_MASK_FPSSE;
    if !has_cpuid_avx {
        allowed &= !(XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512);
    }
    if !has_cpuid_avx512f {
        allowed &= !XFEATURE_MASK_AVX512;
    }
    for i in 2..63u32 {
        let bit = 1u64 << i;
        if (allowed & bit) == 0 {
            continue;
        }
        let kvm_range = supported
            .iter()
            .find(|e| e.function == 0x0000_000d && e.index == i)
            .and_then(|e| {
                let off = e.ebx as usize;
                let len = e.eax as usize;
                (len > 0
                    && off
                        .checked_add(len)
                        .is_some_and(|end| end <= KVM_XSAVE_MAX_SIZE))
                .then_some((off, len))
            });
        if kvm_range.is_none() || kvm_range != host.component_range(bit) {
            allowed &= !bit;
        }
    }
    HostXsave::with_mask(allowed, KVM_XSAVE_MAX_SIZE)
}

/// Standard-format XSAVE area byte size required for `mask` using KVM leaf `0xD` subleaves.
fn xsave_size_for_mask(supported: &[KvmCpuidEntry2], mask: u64) -> u32 {
    let mut size = XSTATE_MIN_SIZE as u32;
    for i in 2..63u32 {
        if (mask & (1u64 << i)) != 0
            && let Some(e) = supported
                .iter()
                .find(|e| e.function == 0x0000_000d && e.index == i)
        {
            size = size.max(e.ebx.saturating_add(e.eax));
        }
    }
    size
}

/// Compacted-format XSAVE area byte size required for `mask` (`CPUID.(0xD, 1).EBX`).
fn xsave_compacted_size_for_mask(supported: &[KvmCpuidEntry2], mask: u64) -> u32 {
    let mut size = XSTATE_MIN_SIZE as u32;
    for i in 2..63u32 {
        if (mask & (1u64 << i)) != 0
            && let Some(e) = supported
                .iter()
                .find(|e| e.function == 0x0000_000d && e.index == i)
        {
            if (e.ecx & (1 << 1)) != 0 {
                size = size.saturating_add(63) & !63;
            }
            size = size.saturating_add(e.eax);
        }
    }
    size
}

pub(super) fn extract_cpu_features(supported: &[KvmCpuidEntry2], xsave: &HostXsave) -> CpuFeatures {
    let (entries, _, _) = build_vcpu_cpuid(supported, xsave, &CpuFeatures::default(), 0);
    let mut f = CpuFeatures::default();
    for e in &entries {
        match (e.function, e.index) {
            (0x0000_0000, _) => {
                f.vendor_id[0..4].copy_from_slice(&e.ebx.to_le_bytes());
                f.vendor_id[4..8].copy_from_slice(&e.edx.to_le_bytes());
                f.vendor_id[8..12].copy_from_slice(&e.ecx.to_le_bytes());
            }
            (0x0000_0001, _) => {
                f.leaf1_ecx = e.ecx;
                f.leaf1_edx = e.edx;
                f.clflush_size = ((e.ebx >> 8) & 0xff) as u8;
            }
            (0x0000_0007, 0) => {
                f.leaf7_ebx = e.ebx;
                f.leaf7_ecx = e.ecx;
                f.leaf7_edx = e.edx;
            }
            (0x0000_0007, 1) => {
                f.leaf7_1_eax = e.eax;
            }
            (0x0000_000d, 0) => {
                f.xcr0 = (e.eax as u64) | ((e.edx as u64) << 32);
            }
            (0x8000_0001, _) => {
                f.ext_leaf1_ecx = e.ecx;
                f.ext_leaf1_edx = e.edx;
            }
            (0x8000_0008, _) => {
                f.phys_addr_bits = (e.eax & 0xff) as u8;
                f.virt_addr_bits = ((e.eax >> 8) & 0xff) as u8;
            }
            _ => {}
        }
    }
    f
}

/// Build masked CPUID entries for a vCPU and return `(entries, enable_osxsave, guest_xcr0)`.
///
/// Passes through vector features (AVX, AVX2, AVX-512) backed by `xsave` and permitted
/// by `mask`, while always hiding `FSGSBASE`, `MPX`, `PKU`/`OSPKE`, `AMX`, `AVX10`, and
/// `APX`. Any caller mask that clears `XSAVE`, `AVX`, `AVX512F`, or the corresponding
/// `xcr0` bits sweeps all dependent CPUID bits and caps leaf `0xD` / `guest_xcr0`
/// consistently so `KVM_GET_XSAVE`/`KVM_SET_XSAVE` and signal frames stay coherent.
pub(super) fn build_vcpu_cpuid(
    supported: &[KvmCpuidEntry2],
    xsave: &HostXsave,
    mask: &CpuFeatures,
    kvm_vcpu_idx: u32,
) -> (Vec<KvmCpuidEntry2>, bool, u64) {
    let mut entries = supported.to_vec();
    let has_mask = *mask != CpuFeatures::default();
    let platform_has_xsave = xsave.has_header();
    let platform_xcr0 = xsave.user_mask;

    let mut supported_leaf1_edx = 0u32;
    let mut supported_ext1_edx = 0u32;
    for e in supported {
        match (e.function, e.index) {
            (0x0000_0001, _) => supported_leaf1_edx = e.edx,
            (0x8000_0001, _) => supported_ext1_edx = e.edx,
            _ => {}
        }
    }

    let mut guest_leaf1_ecx = 0u32;
    let mut guest_leaf7_ebx = 0u32;
    for e in &mut entries {
        match (e.function, e.index) {
            (0x0000_0000, _) if has_mask && mask.vendor_id != [0u8; 12] => {
                e.ebx = u32::from_le_bytes([
                    mask.vendor_id[0],
                    mask.vendor_id[1],
                    mask.vendor_id[2],
                    mask.vendor_id[3],
                ]);
                e.edx = u32::from_le_bytes([
                    mask.vendor_id[4],
                    mask.vendor_id[5],
                    mask.vendor_id[6],
                    mask.vendor_id[7],
                ]);
                e.ecx = u32::from_le_bytes([
                    mask.vendor_id[8],
                    mask.vendor_id[9],
                    mask.vendor_id[10],
                    mask.vendor_id[11],
                ]);
            }
            (0x0000_0001, _) => {
                // Set per-vCPU initial APIC ID in EBX[31:24].
                e.ebx = (e.ebx & 0x00ff_ffff) | ((kvm_vcpu_idx & 0xff) << 24);
                if has_mask {
                    e.ecx &= mask.leaf1_ecx;
                    e.edx = (e.edx & mask.leaf1_edx) | (supported_leaf1_edx & REQUIRED_LEAF1_EDX);
                    if mask.clflush_size != 0 {
                        e.ebx = (e.ebx & !0x0000_ff00) | ((mask.clflush_size as u32) << 8);
                    }
                }
                if !platform_has_xsave {
                    e.ecx &= !(CPUID_LEAF1_ECX_XSAVE | CPUID_LEAF1_ECX_OSXSAVE);
                }
                if (e.ecx & CPUID_LEAF1_ECX_XSAVE) == 0 {
                    e.ecx &= !CPUID_LEAF1_ECX_OSXSAVE;
                }
                guest_leaf1_ecx = e.ecx;
            }
            (0x0000_0007, 0) => {
                if has_mask {
                    e.ebx &= mask.leaf7_ebx;
                    e.ecx &= mask.leaf7_ecx;
                    e.edx &= mask.leaf7_edx;
                }
                // Always hide FSGSBASE (Ring 3 must not mutate FS.base/GS.base behind `Regs`),
                // MPX, PKU/OSPKE, and AMX.
                e.ebx &= !CPUID_LEAF7_EBX_ALWAYS_STRIP;
                e.ecx &= !CPUID_LEAF7_ECX_ALWAYS_STRIP;
                e.edx &= !CPUID_LEAF7_EDX_ALWAYS_STRIP;
                guest_leaf7_ebx = e.ebx;
            }
            (0x0000_0007, 1) => {
                if has_mask {
                    e.eax &= mask.leaf7_1_eax;
                }
                e.eax &= !CPUID_LEAF7_1_EAX_ALWAYS_STRIP;
                e.edx &= !CPUID_LEAF7_1_EDX_ALWAYS_STRIP;
            }
            (0x8000_0001, _) => {
                if has_mask {
                    e.ecx &= mask.ext_leaf1_ecx;
                    e.edx = (e.edx & mask.ext_leaf1_edx) | (supported_ext1_edx & REQUIRED_EXT1_EDX);
                }
            }
            (0x8000_0008, _) if has_mask => {
                let cur_phys = (e.eax & 0xff) as u8;
                let cur_virt = ((e.eax >> 8) & 0xff) as u8;
                let new_phys = if mask.phys_addr_bits != 0 {
                    cur_phys.min(mask.phys_addr_bits)
                } else {
                    cur_phys
                };
                let new_virt = if mask.virt_addr_bits != 0 {
                    cur_virt.min(mask.virt_addr_bits)
                } else {
                    cur_virt
                };
                e.eax = (e.eax & !0xffff) | (new_phys as u32) | ((new_virt as u32) << 8);
            }
            _ => {}
        }
    }

    // Determine effective `guest_xcr0` and vector tiers by intersecting platform XSAVE
    // capabilities, guest CPUID feature bits, and any caller `mask.xcr0`.
    let guest_has_xsave = platform_has_xsave && (guest_leaf1_ecx & CPUID_LEAF1_ECX_XSAVE) != 0;
    let mut guest_xcr0 = if guest_has_xsave {
        let mut x = platform_xcr0;
        if has_mask && mask.xcr0 != 0 {
            x &= mask.xcr0;
        }
        x | XFEATURE_MASK_FPSSE
    } else {
        XFEATURE_MASK_FPSSE
    };

    let guest_has_avx = guest_has_xsave
        && (guest_leaf1_ecx & CPUID_LEAF1_ECX_AVX) != 0
        && (guest_xcr0 & XFEATURE_MASK_YMM) != 0;
    if !guest_has_avx {
        guest_xcr0 &= !(XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512);
    }

    let guest_has_avx512 = guest_has_avx
        && (guest_leaf7_ebx & CPUID_LEAF7_EBX_AVX512F) != 0
        && (guest_xcr0 & XFEATURE_MASK_AVX512) == XFEATURE_MASK_AVX512;
    if !guest_has_avx512 {
        guest_xcr0 &= !XFEATURE_MASK_AVX512;
    }

    // Dependent-feature sweep: clear any CPUID bit whose required XCR0 tier is absent.
    if !guest_has_avx || !guest_has_avx512 {
        for e in &mut entries {
            match (e.function, e.index) {
                (0x0000_0001, _) if !guest_has_avx => {
                    e.ecx &= !CPUID_LEAF1_ECX_AVX_DEPS;
                }
                (0x0000_0007, 0) => {
                    if !guest_has_avx {
                        e.ebx &= !CPUID_LEAF7_EBX_AVX_DEPS;
                        e.ecx &= !CPUID_LEAF7_ECX_AVX_DEPS;
                    }
                    if !guest_has_avx512 {
                        e.ebx &= !CPUID_LEAF7_EBX_AVX512_DEPS;
                        e.ecx &= !CPUID_LEAF7_ECX_AVX512_DEPS;
                        e.edx &= !CPUID_LEAF7_EDX_AVX512_DEPS;
                    }
                }
                (0x0000_0007, 1) => {
                    if !guest_has_avx {
                        e.eax &= !CPUID_LEAF7_1_EAX_AVX_DEPS;
                        e.edx &= !CPUID_LEAF7_1_EDX_AVX_DEPS;
                    }
                    if !guest_has_avx512 {
                        e.eax &= !CPUID_LEAF7_1_EAX_AVX512_DEPS;
                    }
                }
                (0x8000_0001, _) if !guest_has_avx => {
                    e.ecx &= !CPUID_EXT1_ECX_AVX_DEPS;
                }
                _ => {}
            }
        }
    }

    if guest_has_xsave {
        let std_sz = xsave_size_for_mask(supported, guest_xcr0);
        let compact_sz = xsave_compacted_size_for_mask(supported, guest_xcr0);
        for e in &mut entries {
            if e.function == 0x0000_000d {
                if e.index == 0 {
                    e.eax = guest_xcr0 as u32;
                    e.edx = (guest_xcr0 >> 32) as u32;
                    e.ebx = std_sz;
                    e.ecx = std_sz;
                } else if e.index == 1 {
                    e.ecx = 0;
                    e.edx = 0;
                    if e.ebx != 0 {
                        e.ebx = compact_sz;
                    }
                }
            }
        }
        // Retain only leaf `0xD` component subleaves (`index >= 2`) enabled in `guest_xcr0`.
        entries.retain(|e| {
            !(e.function == 0x0000_000d
                && e.index >= 2
                && (e.index >= 63 || (guest_xcr0 & (1u64 << e.index)) == 0))
        });
    } else {
        entries.retain(|e| e.function != 0x0000_000d);
    }

    (entries, guest_has_xsave, guest_xcr0)
}

#[cfg(test)]
#[path = "cpuid_test.rs"]
mod tests;
