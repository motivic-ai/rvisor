//! Vendor-scoped arm64 CPU generation tags (`arm64-v8.2`, `arm64-neoverse-v2`)
//! and explicit `ID_AA64*` allowlists for Vivid VM snapshot portability (`#2156`, D11).
//!
//! Each tag defines:
//! 1. **Minimum host requirements** (`required_mask` + `target` + `min_ipa_bits`):
//!    verified before advertising the tag in `--probe` or building a VM with it.
//! 2. **Explicit guest allowlist clamp** (`clamp_mask` + `target`): applied via
//!    `KVM_SET_ONE_REG` on writable `ID_AA64*` system registers before the first
//!    `KVM_RUN` and before `machine_view::read` so newer silicon or kernel updates
//!    never leak unallowlisted features into guests or break snapshot portability.
//!
//! Nibble comparisons respect ARMv8/v9 signed vs unsigned 4-bit ID fields
//! (e.g. `ID_AA64PFR0_EL1.{FP, AdvSIMD}` and `ID_AA64MMFR0_EL1.TGran4*`, where
//! `0xF` = `-1` encodes "not implemented").

use core::ffi::c_long;
use std::os::fd::{AsRawFd, RawFd};

use rvisor_kernel_core::PlatformError;

use super::super::sys::{ENOENT, errno_to_platform_error, kvm_ioctl};
use super::super::vm::Kvm;
use super::machine_state::{get_one_reg_u64, set_one_reg_u64};
use super::uapi::{
    KVM_ARM_PREFERRED_TARGET, KVM_ARM_VCPU_INIT, KVM_ARM_VCPU_PSCI_0_2, KVM_CAP_ARM_PSCI_0_2,
    KVM_CAP_ARM_VM_IPA_SIZE, KvmVcpuInit, arm64_sys_reg,
};

// `ID_AA64*` KVM one-reg identifiers (`arch/arm64/include/uapi/asm/kvm.h`).
pub(super) const ID_AA64PFR0_EL1: u64 = arm64_sys_reg(3, 0, 0, 4, 0);
pub(super) const ID_AA64PFR1_EL1: u64 = arm64_sys_reg(3, 0, 0, 4, 1);
pub(super) const ID_AA64ISAR0_EL1: u64 = arm64_sys_reg(3, 0, 0, 6, 0);
pub(super) const ID_AA64ISAR1_EL1: u64 = arm64_sys_reg(3, 0, 0, 6, 1);
pub(super) const ID_AA64ISAR2_EL1: u64 = arm64_sys_reg(3, 0, 0, 6, 2);
pub(super) const ID_AA64MMFR0_EL1: u64 = arm64_sys_reg(3, 0, 0, 7, 0);
pub(super) const ID_AA64MMFR1_EL1: u64 = arm64_sys_reg(3, 0, 0, 7, 1);
pub(super) const ID_AA64MMFR2_EL1: u64 = arm64_sys_reg(3, 0, 0, 7, 2);

/// Signed 4-bit field bitmasks (bit `i` = nibble `[4*i + 3 : 4*i]` is signed two's-complement).
const PFR0_SIGNED: u16 = (1 << 4) | (1 << 5); // FP [19:16], AdvSIMD [23:20]
const MMFR0_SIGNED: u16 = (1 << 6) | (1 << 7) | (1 << 9) | (1 << 10); // TGran64/4 and *_2

/// Vendor-scoped versioned arm64 CPU generation tags for Vivid VM placement and
/// snapshot portability (`#2156`, D11).
///
/// Ordered from baseline to newest generation so probing emits tags in deterministic
/// ascending order (`arm64-v8.2,arm64-neoverse-v2`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(u8)]
pub enum Arm64CpuTag {
    /// Baseline cloud ARMv8.2-A server profile (Neoverse N1, Graviton2, Altra,
    /// Graviton3, Neoverse V2).
    Arm64V82 = 1,
    /// ARMv9.0-A Neoverse V2 server profile (Graviton4, NVIDIA Grace, Neoverse V2).
    /// Strict superset of [`Self::Arm64V82`].
    Arm64NeoverseV2 = 2,
}

impl Arm64CpuTag {
    /// All supported arm64 CPU generation tags in deterministic ascending order.
    pub const ALL: &'static [Self] = &[Self::Arm64V82, Self::Arm64NeoverseV2];

    /// Canonical wire / CLI / `--probe` tag string.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Arm64V82 => "arm64-v8.2",
            Self::Arm64NeoverseV2 => "arm64-neoverse-v2",
        }
    }

    /// Parse a canonical arm64 CPU generation tag string.
    #[inline]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "arm64-v8.2" => Some(Self::Arm64V82),
            "arm64-neoverse-v2" => Some(Self::Arm64NeoverseV2),
            _ => None,
        }
    }

    /// Stable single-byte encoding stored inside `Arm64VmConfig` (`RVAC0002`).
    #[inline]
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    /// Decode a single-byte tag from `Arm64VmConfig` (`0` is reserved for `None`).
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Arm64V82),
            2 => Some(Self::Arm64NeoverseV2),
            _ => None,
        }
    }

    /// Minimum KVM IPA width (bits) required by this profile (`1 << 40` matches Vivid arm64 layout).
    #[inline]
    pub const fn min_ipa_bits(self) -> u8 {
        match self {
            Self::Arm64V82 | Self::Arm64NeoverseV2 => 40,
        }
    }
}

/// Snapshot of the arm64 KVM `ID_AA64*` registers governed by [`Arm64CpuTag`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Arm64IdRegSnapshot {
    pub pfr0: u64,
    pub pfr1: u64,
    pub isar0: u64,
    pub isar1: u64,
    /// `None` on older host kernels that do not expose `ID_AA64ISAR2_EL1`.
    pub isar2: Option<u64>,
    pub mmfr0: u64,
    pub mmfr1: u64,
    pub mmfr2: u64,
}

impl Arm64IdRegSnapshot {
    /// Read the governed `ID_AA64*` registers from an initialized KVM vCPU fd.
    pub(super) fn read_from_vcpu(vcpu_fd: RawFd) -> Result<Self, PlatformError> {
        let isar2 = match get_one_reg_u64(vcpu_fd, ID_AA64ISAR2_EL1) {
            Ok(v) => Some(v),
            Err(PlatformError::Backend(e)) if e == ENOENT => None,
            Err(e) => return Err(e),
        };
        Ok(Self {
            pfr0: get_one_reg_u64(vcpu_fd, ID_AA64PFR0_EL1)?,
            pfr1: get_one_reg_u64(vcpu_fd, ID_AA64PFR1_EL1)?,
            isar0: get_one_reg_u64(vcpu_fd, ID_AA64ISAR0_EL1)?,
            isar1: get_one_reg_u64(vcpu_fd, ID_AA64ISAR1_EL1)?,
            isar2,
            mmfr0: get_one_reg_u64(vcpu_fd, ID_AA64MMFR0_EL1)?,
            mmfr1: get_one_reg_u64(vcpu_fd, ID_AA64MMFR1_EL1)?,
            mmfr2: get_one_reg_u64(vcpu_fd, ID_AA64MMFR2_EL1)?,
        })
    }
}

/// Declarative nibble allowlist and requirement specification for one `ID_AA64*` register.
#[derive(Copy, Clone, Debug)]
struct IdRegRule {
    /// Bitmask of signed 4-bit nibbles (bit `i` corresponds to nibble `[4*i+3 : 4*i]`).
    signed_nibbles: u16,
    /// Nibble mask (`0xF` per checked nibble) of fields the host MUST satisfy (`host >= target`).
    required_mask: u64,
    /// Nibble mask (`0xF` per clamped nibble) of writable fields clamped to `min(host, target)`.
    clamp_mask: u64,
    /// Target 4-bit values for nibbles selected by `required_mask | clamp_mask`.
    target: u64,
}

#[inline]
const fn nib(nibble_idx: u32, val: u64) -> u64 {
    (val & 0xF) << (nibble_idx * 4)
}

#[inline]
const fn mask(nibble_idx: u32) -> u64 {
    0xFu64 << (nibble_idx * 4)
}

#[inline]
const fn signed_nibble(n: u64) -> i8 {
    (((n & 0xF) as u8) << 4) as i8 >> 4
}

impl IdRegRule {
    /// Returns `true` iff every nibble in `required_mask` satisfies `host >= target`.
    const fn host_satisfies(self, host: u64) -> bool {
        let mut i = 0u32;
        while i < 16 {
            let shift = i * 4;
            if ((self.required_mask >> shift) & 0xF) != 0 {
                let h = (host >> shift) & 0xF;
                let t = (self.target >> shift) & 0xF;
                if (self.signed_nibbles & (1u16 << i)) != 0 {
                    if signed_nibble(h) < signed_nibble(t) {
                        return false;
                    }
                } else if h < t {
                    return false;
                }
            }
            i += 1;
        }
        true
    }

    /// Clamp every nibble in `clamp_mask` down to `min(host, target)` while preserving
    /// all KVM-fixed / non-governed nibbles untouched.
    const fn clamp(self, host: u64) -> u64 {
        let mut out = host;
        let mut i = 0u32;
        while i < 16 {
            let shift = i * 4;
            if ((self.clamp_mask >> shift) & 0xF) != 0 {
                let h = (host >> shift) & 0xF;
                let t = (self.target >> shift) & 0xF;
                let clamped = if (self.signed_nibbles & (1u16 << i)) != 0 {
                    if signed_nibble(h) > signed_nibble(t) {
                        t
                    } else {
                        h
                    }
                } else if h > t {
                    t
                } else {
                    h
                };
                out = (out & !(0xFu64 << shift)) | (clamped << shift);
            }
            i += 1;
        }
        out
    }
}

struct ProfileRules {
    pfr0: IdRegRule,
    pfr1: IdRegRule,
    isar0: IdRegRule,
    isar1: IdRegRule,
    isar2: IdRegRule,
    mmfr0: IdRegRule,
    mmfr1: IdRegRule,
    mmfr2: IdRegRule,
}

// ---------------------------------------------------------------------------
// Explicit arm64 CPU generation allowlists (ARM DDI 0487 nibble definitions)
// ---------------------------------------------------------------------------

const PROFILE_ARM64_V82: ProfileRules = ProfileRules {
    // ID_AA64PFR0_EL1:
    //   Required: EL0>=1 (n0), EL1>=1 (n1), FP>=0 (n4, signed), AdvSIMD>=0 (n5, signed), GIC>=1 (n6).
    //   Clamped:  FP=0 (n4), AdvSIMD=0 (n5), SVE=0 (n8), DIT=0 (n12).
    //   (KVM requires FP == AdvSIMD; clamping both to 0 keeps them identical on v8.2.)
    pfr0: IdRegRule {
        signed_nibbles: PFR0_SIGNED,
        required_mask: mask(0) | mask(1) | mask(4) | mask(5) | mask(6),
        clamp_mask: mask(4) | mask(5) | mask(8) | mask(12),
        target: nib(0, 1) | nib(1, 1) | nib(4, 0) | nib(5, 0) | nib(6, 1),
    },
    // ID_AA64PFR1_EL1:
    //   Clamped to 0 on v8.2: BT (n0), SSBS (n1), MTE (n2), SME (n6).
    pfr1: IdRegRule {
        signed_nibbles: 0,
        required_mask: 0,
        clamp_mask: mask(0) | mask(1) | mask(2) | mask(6),
        target: 0,
    },
    // ID_AA64ISAR0_EL1:
    //   Required & clamped: AES=2 (n1, AES+PMULL), SHA1=1 (n2), SHA2=1 (n3, SHA256),
    //     CRC32=1 (n4), Atomic=2 (n5, LSE), RDM=1 (n7), DP=1 (n11, DotProd).
    //   Clamped to 0: TME (n6), SHA3 (n8), SM3 (n9), SM4 (n10), FHM (n12), TS (n13),
    //     TLB (n14), RNDR (n15).
    isar0: IdRegRule {
        signed_nibbles: 0,
        required_mask: mask(1) | mask(2) | mask(3) | mask(4) | mask(5) | mask(7) | mask(11),
        clamp_mask: mask(1)
            | mask(2)
            | mask(3)
            | mask(4)
            | mask(5)
            | mask(6)
            | mask(7)
            | mask(8)
            | mask(9)
            | mask(10)
            | mask(11)
            | mask(12)
            | mask(13)
            | mask(14)
            | mask(15),
        target: nib(1, 2) | nib(2, 1) | nib(3, 1) | nib(4, 1) | nib(5, 2) | nib(7, 1) | nib(11, 1),
    },
    // ID_AA64ISAR1_EL1:
    //   Required & clamped: DPB=1 (n0), LRCPC=1 (n5).
    //   Clamped to 0: APA (n1), API (n2), JSCVT (n3), FCMA (n4), GPA (n6), GPI (n7),
    //     FRINTTS (n8), SB (n9), SPECRES (n10), BF16 (n11), DGH (n12), I8MM (n13),
    //     XS (n14), LS64 (n15).
    isar1: IdRegRule {
        signed_nibbles: 0,
        required_mask: mask(0) | mask(5),
        clamp_mask: u64::MAX,
        target: nib(0, 1) | nib(5, 1),
    },
    // ID_AA64ISAR2_EL1 (optional on older kernels):
    //   Clamped to 0: WFxT (n0), RPRES (n1), MOPS (n4), BC (n5), CLRBHB (n7), CSSC (n13).
    isar2: IdRegRule {
        signed_nibbles: 0,
        required_mask: 0,
        clamp_mask: mask(0) | mask(1) | mask(4) | mask(5) | mask(7) | mask(13),
        target: 0,
    },
    // ID_AA64MMFR0_EL1:
    //   Required: PARange>=2 (n0, >=40-bit PA), TGran4>=0 (n7, signed: != 0xF => 4 KiB supported).
    //   Not clamped (fixed by host/VM IPA config).
    mmfr0: IdRegRule {
        signed_nibbles: MMFR0_SIGNED,
        required_mask: mask(0) | mask(7),
        clamp_mask: 0,
        target: nib(0, 2) | nib(7, 0),
    },
    // ID_AA64MMFR1_EL1:
    //   Required & clamped: HAFDBS=1 (n0), HPDS=1 (n3), PAN=2 (n5).
    //   Clamped to 0: AFP (n11).
    mmfr1: IdRegRule {
        signed_nibbles: 0,
        required_mask: mask(0) | mask(3) | mask(5),
        clamp_mask: mask(0) | mask(3) | mask(5) | mask(11),
        target: nib(0, 1) | nib(3, 1) | nib(5, 2),
    },
    // ID_AA64MMFR2_EL1:
    //   Clamped to 0 on v8.2: ST/TTST (n7), AT/LSE2 (n8), BBM (n13).
    mmfr2: IdRegRule {
        signed_nibbles: 0,
        required_mask: 0,
        clamp_mask: mask(7) | mask(8) | mask(13),
        target: 0,
    },
};

const PROFILE_ARM64_NEOVERSE_V2: ProfileRules = ProfileRules {
    // ID_AA64PFR0_EL1:
    //   Required: EL0>=1 (n0), EL1>=1 (n1), FP>=1 (n4, FP16), AdvSIMD>=1 (n5, FP16),
    //     GIC>=1 (n6), DIT>=1 (n12).
    //   Clamped: FP=1 (n4), AdvSIMD=1 (n5), SVE=0 (n8, SVE not enabled in VCPU_INIT), DIT=1 (n12).
    pfr0: IdRegRule {
        signed_nibbles: PFR0_SIGNED,
        required_mask: mask(0) | mask(1) | mask(4) | mask(5) | mask(6) | mask(12),
        clamp_mask: mask(4) | mask(5) | mask(8) | mask(12),
        target: nib(0, 1) | nib(1, 1) | nib(4, 1) | nib(5, 1) | nib(6, 1) | nib(12, 1),
    },
    // ID_AA64PFR1_EL1:
    //   Required & clamped: BT=1 (n0, BTI), SSBS=2 (n1, SSBS2).
    //   Clamped to 0: MTE (n2), SME (n6).
    pfr1: IdRegRule {
        signed_nibbles: 0,
        required_mask: mask(0) | mask(1),
        clamp_mask: mask(0) | mask(1) | mask(2) | mask(6),
        target: nib(0, 1) | nib(1, 2),
    },
    // ID_AA64ISAR0_EL1:
    //   Adds SHA2=2 (SHA512), SHA3=1, FHM=1, TS=2 (FlagM2), TLB=2 (TLBIRANGE) over v8.2.
    //   Clamps RNDR=0 so cloud VMs without guest TRNG match bare-metal Neoverse V2.
    isar0: IdRegRule {
        signed_nibbles: 0,
        required_mask: mask(1)
            | mask(2)
            | mask(3)
            | mask(4)
            | mask(5)
            | mask(7)
            | mask(8)
            | mask(11)
            | mask(12)
            | mask(13)
            | mask(14),
        clamp_mask: mask(1)
            | mask(2)
            | mask(3)
            | mask(4)
            | mask(5)
            | mask(6)
            | mask(7)
            | mask(8)
            | mask(9)
            | mask(10)
            | mask(11)
            | mask(12)
            | mask(13)
            | mask(14)
            | mask(15),
        target: nib(1, 2)
            | nib(2, 1)
            | nib(3, 2)
            | nib(4, 1)
            | nib(5, 2)
            | nib(7, 1)
            | nib(8, 1)
            | nib(11, 1)
            | nib(12, 1)
            | nib(13, 2)
            | nib(14, 2),
    },
    // ID_AA64ISAR1_EL1:
    //   Adds DPB=2 (DPB2), JSCVT=1, FCMA=1, LRCPC=2 (LRCPC2), FRINTTS=1, SB=1,
    //     SPECRES=1, BF16=1, I8MM=1 over v8.2. PAC nibbles stay 0 (not requested in VCPU_INIT).
    isar1: IdRegRule {
        signed_nibbles: 0,
        required_mask: mask(0)
            | mask(3)
            | mask(4)
            | mask(5)
            | mask(8)
            | mask(9)
            | mask(10)
            | mask(11)
            | mask(13),
        clamp_mask: u64::MAX,
        target: nib(0, 2)
            | nib(3, 1)
            | nib(4, 1)
            | nib(5, 2)
            | nib(8, 1)
            | nib(9, 1)
            | nib(10, 1)
            | nib(11, 1)
            | nib(13, 1),
    },
    // ID_AA64ISAR2_EL1: clamp ARMv8.7+ extensions to 0 for ARMv9.0-A Neoverse V2 stability.
    isar2: IdRegRule {
        signed_nibbles: 0,
        required_mask: 0,
        clamp_mask: mask(0) | mask(1) | mask(4) | mask(5) | mask(7) | mask(13),
        target: 0,
    },
    mmfr0: IdRegRule {
        signed_nibbles: MMFR0_SIGNED,
        required_mask: mask(0) | mask(7),
        clamp_mask: 0,
        target: nib(0, 2) | nib(7, 0),
    },
    // ID_AA64MMFR1_EL1: HAFDBS=2, HPDS=1, PAN=2, AFP=0.
    mmfr1: IdRegRule {
        signed_nibbles: 0,
        required_mask: mask(0) | mask(3) | mask(5),
        clamp_mask: mask(0) | mask(3) | mask(5) | mask(11),
        target: nib(0, 2) | nib(3, 1) | nib(5, 2),
    },
    // ID_AA64MMFR2_EL1: ST=1 (TTST), AT=1 (LSE2), BBM=1 (ARMv8.4).
    mmfr2: IdRegRule {
        signed_nibbles: 0,
        required_mask: mask(7) | mask(8) | mask(13),
        clamp_mask: mask(7) | mask(8) | mask(13),
        target: nib(7, 1) | nib(8, 1) | nib(13, 1),
    },
};

const fn rules_for(tag: Arm64CpuTag) -> &'static ProfileRules {
    match tag {
        Arm64CpuTag::Arm64V82 => &PROFILE_ARM64_V82,
        Arm64CpuTag::Arm64NeoverseV2 => &PROFILE_ARM64_NEOVERSE_V2,
    }
}

/// Returns `true` iff a host exposing `snapshot` and `host_ipa_bits` strictly
/// satisfies every requirement of `tag`.
pub fn host_satisfies_tag(
    tag: Arm64CpuTag,
    snapshot: &Arm64IdRegSnapshot,
    host_ipa_bits: u8,
) -> bool {
    if host_ipa_bits < tag.min_ipa_bits() {
        return false;
    }
    let r = rules_for(tag);
    r.pfr0.host_satisfies(snapshot.pfr0)
        && r.pfr1.host_satisfies(snapshot.pfr1)
        && r.isar0.host_satisfies(snapshot.isar0)
        && r.isar1.host_satisfies(snapshot.isar1)
        && snapshot.isar2.is_none_or(|v| r.isar2.host_satisfies(v))
        && r.mmfr0.host_satisfies(snapshot.mmfr0)
        && r.mmfr1.host_satisfies(snapshot.mmfr1)
        && r.mmfr2.host_satisfies(snapshot.mmfr2)
}

/// Return all [`Arm64CpuTag`]s strictly satisfied by `(snapshot, host_ipa_bits)` in
/// deterministic ascending order.
pub fn supported_tags_for_snapshot(
    snapshot: &Arm64IdRegSnapshot,
    host_ipa_bits: u8,
) -> Vec<Arm64CpuTag> {
    Arm64CpuTag::ALL
        .iter()
        .copied()
        .filter(|&tag| host_satisfies_tag(tag, snapshot, host_ipa_bits))
        .collect()
}

/// Verify that `(snapshot, host_ipa_bits)` satisfies `tag` and return the clamped
/// guest-visible `ID_AA64*` register values.
pub fn compute_masked_regs(
    tag: Arm64CpuTag,
    snapshot: &Arm64IdRegSnapshot,
    host_ipa_bits: u8,
) -> Result<Arm64IdRegSnapshot, PlatformError> {
    if !host_satisfies_tag(tag, snapshot, host_ipa_bits) {
        return Err(PlatformError::Unsupported);
    }
    let r = rules_for(tag);
    Ok(Arm64IdRegSnapshot {
        pfr0: r.pfr0.clamp(snapshot.pfr0),
        pfr1: r.pfr1.clamp(snapshot.pfr1),
        isar0: r.isar0.clamp(snapshot.isar0),
        isar1: r.isar1.clamp(snapshot.isar1),
        isar2: snapshot.isar2.map(|v| r.isar2.clamp(v)),
        mmfr0: r.mmfr0.clamp(snapshot.mmfr0),
        mmfr1: r.mmfr1.clamp(snapshot.mmfr1),
        mmfr2: r.mmfr2.clamp(snapshot.mmfr2),
    })
}

/// Verify and clamp `vcpu_fd`'s VM-scoped `ID_AA64*` registers to `tag`'s allowlist.
///
/// Must be called after `KVM_ARM_VCPU_INIT` and before the first `KVM_RUN` (and
/// before `machine_view::read`). Skips `KVM_SET_ONE_REG` for registers whose current
/// value already equals the clamped target; fails closed with
/// [`PlatformError::Unsupported`] if the host lacks a required feature or if the
/// host kernel rejects writable ID registers.
pub(super) fn apply_to_vcpu(
    vcpu_fd: RawFd,
    host_ipa_bits: u8,
    tag: Arm64CpuTag,
) -> Result<(), PlatformError> {
    let current = Arm64IdRegSnapshot::read_from_vcpu(vcpu_fd)?;
    let desired = compute_masked_regs(tag, &current, host_ipa_bits)?;

    let write_if_changed = |id: u64, cur: u64, dst: u64| -> Result<(), PlatformError> {
        if cur != dst {
            set_one_reg_u64(vcpu_fd, id, dst).map_err(|_| PlatformError::Unsupported)?;
        }
        Ok(())
    };

    write_if_changed(ID_AA64PFR0_EL1, current.pfr0, desired.pfr0)?;
    write_if_changed(ID_AA64PFR1_EL1, current.pfr1, desired.pfr1)?;
    write_if_changed(ID_AA64ISAR0_EL1, current.isar0, desired.isar0)?;
    write_if_changed(ID_AA64ISAR1_EL1, current.isar1, desired.isar1)?;
    if let (Some(cur), Some(dst)) = (current.isar2, desired.isar2) {
        write_if_changed(ID_AA64ISAR2_EL1, cur, dst)?;
    }
    write_if_changed(ID_AA64MMFR0_EL1, current.mmfr0, desired.mmfr0)?;
    write_if_changed(ID_AA64MMFR1_EL1, current.mmfr1, desired.mmfr1)?;
    write_if_changed(ID_AA64MMFR2_EL1, current.mmfr2, desired.mmfr2)?;
    Ok(())
}

/// Probe host KVM against every [`Arm64CpuTag`] allowlist, returning all tags
/// strictly satisfied AND accepted by host KVM's `KVM_SET_ONE_REG` ID-register
/// masking in deterministic ascending order.
pub fn probe_supported_cpu_tags(kvm: &Kvm) -> Result<Vec<Arm64CpuTag>, PlatformError> {
    if kvm.check_extension(KVM_CAP_ARM_PSCI_0_2) <= 0 {
        return Err(PlatformError::Unsupported);
    }
    let host_ipa_raw = kvm.check_extension(KVM_CAP_ARM_VM_IPA_SIZE);
    let host_ipa_bits = u8::try_from(host_ipa_raw).unwrap_or(0);
    if host_ipa_bits < 32 {
        return Err(PlatformError::Unsupported);
    }

    let mut supported = Vec::new();
    for &tag in Arm64CpuTag::ALL {
        if host_ipa_bits < tag.min_ipa_bits() {
            continue;
        }
        let vm = kvm.create_vm(c_long::from(tag.min_ipa_bits()))?;
        let mut init = KvmVcpuInit::default();
        kvm_ioctl(
            vm.as_raw_fd(),
            KVM_ARM_PREFERRED_TARGET,
            (&raw mut init) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        init.features[0] |= 1u32 << KVM_ARM_VCPU_PSCI_0_2;
        let vcpu_fd = vm.create_vcpu(0).map_err(errno_to_platform_error)?;
        kvm_ioctl(
            vcpu_fd.as_raw_fd(),
            KVM_ARM_VCPU_INIT,
            (&raw const init) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        if apply_to_vcpu(vcpu_fd.as_raw_fd(), host_ipa_bits, tag).is_ok() {
            supported.push(tag);
        }
    }
    Ok(supported)
}

#[cfg(test)]
#[path = "cpu_profile_test.rs"]
mod tests;
