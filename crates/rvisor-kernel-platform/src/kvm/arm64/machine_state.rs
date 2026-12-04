//! Linux arm64 KVM [`Machine`] configuration encoding, state capture, and restore.

use core::ffi::c_long;
use core::mem::size_of;
use std::os::fd::RawFd;

use rvisor_kernel_core::PlatformError;

use super::super::machine::{Machine, MachineRestoreError, VcpuFd, VcpuGuard};
use super::super::sys::{
    E2BIG, KVM_GET_MP_STATE, KVM_SET_DEVICE_ATTR, KVM_SET_MP_STATE, KvmDeviceAttr, KvmMpState,
    errno_to_platform_error, kvm_ioctl,
};
use super::machine::{Arm64, Arm64VcpuConfig, Arm64VmConfig, SPI_COUNT};
use super::uapi::{
    GICD_CTLR, GICD_ICFGR, GICD_IGROUPR, GICD_IIDR, GICD_IPRIORITYR, GICD_IROUTER, GICD_ISACTIVER,
    GICD_ISENABLER, GICD_ISPENDR, GICD_STATUSR, GICR_CTLR, GICR_ICFGR0, GICR_ICFGR1, GICR_IGROUPR0,
    GICR_IPRIORITYR0, GICR_ISACTIVER0, GICR_ISENABLER0, GICR_ISPENDR0, GICR_PENDBASER,
    GICR_PROPBASER, GICR_STATUSR, GICR_WAKER, ICC_AP0R_EL1, ICC_AP1R_EL1, ICC_BPR0_EL1,
    ICC_BPR1_EL1, ICC_CTLR_EL1, ICC_IGRPEN0_EL1, ICC_IGRPEN1_EL1, ICC_PMR_EL1, ICC_SRE_EL1,
    KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS, KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
    KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
    KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT, KVM_GET_DEVICE_ATTR, KVM_GET_ONE_REG, KVM_GET_REG_LIST,
    KVM_GET_VCPU_EVENTS, KVM_REG_ARCH_MASK, KVM_REG_ARM_COPROC_CORE, KVM_REG_ARM_COPROC_DEMUX,
    KVM_REG_ARM_COPROC_FW, KVM_REG_ARM_COPROC_FW_FEAT_BMAP, KVM_REG_ARM_COPROC_MASK,
    KVM_REG_ARM_COPROC_SHIFT, KVM_REG_ARM_COPROC_SYSREG, KVM_REG_ARM_PTIMER_CNT,
    KVM_REG_ARM_PTIMER_CTL, KVM_REG_ARM_PTIMER_CVAL, KVM_REG_ARM_TIMER_CNT, KVM_REG_ARM_TIMER_CTL,
    KVM_REG_ARM_TIMER_CVAL, KVM_REG_ARM64, KVM_REG_ARM64_SYSREG_MPIDR_EL1, KVM_REG_SIZE_MASK,
    KVM_REG_SIZE_SHIFT, KVM_SET_ONE_REG, KVM_SET_VCPU_EVENTS, KvmOneReg, KvmVcpuEvents,
    VGIC_LEVEL_INFO_LINE_LEVEL,
};

const CONFIG_MAGIC: &[u8; 8] = b"RVAC0001";
const STATE_MAGIC: &[u8; 8] = b"RVVA0001";
const CONFIG_LEN: usize = 8 + 1 + 8 + 8 + 4;
const MAX_VCPUS: usize = 512;

const SPI_WORDS: usize = (SPI_COUNT / 32) as usize;
const SPI_PRIO_REGS: usize = (SPI_COUNT / 4) as usize;
const SPI_CFG_REGS: usize = (SPI_COUNT / 16) as usize;
const SPI_ROUTER_REGS: usize = SPI_COUNT as usize;
const REDIST_PRIO_REGS: usize = 8;

// Written last per vCPU: counters first, then compare values, then control registers.
const DEFERRED_TIMER_REGS: [u64; 6] = [
    KVM_REG_ARM_TIMER_CNT,
    KVM_REG_ARM_PTIMER_CNT,
    KVM_REG_ARM_TIMER_CVAL,
    KVM_REG_ARM_PTIMER_CVAL,
    KVM_REG_ARM_TIMER_CTL,
    KVM_REG_ARM_PTIMER_CTL,
];

/// Marker for `#[repr(C)]` KVM UAPI structs made solely of explicit integer
/// fields with no uninitialized padding bytes.
///
/// # Safety
///
/// Implementing types must be `#[repr(C)]`, contain zero compiler padding bytes,
/// and accept every bit pattern as a valid value.
unsafe trait UapiPod: Copy + Default {}

// SAFETY: `KvmMpState` is `#[repr(C)]` wrapping a single `u32` (4 bytes) with zero padding.
unsafe impl UapiPod for KvmMpState {}
// SAFETY: `KvmVcpuEvents` is `#[repr(C)]` with `3 * u8 + [u8; 5] + u64 + [u32; 12] = 64` bytes
// and zero compiler padding; every bit pattern is valid.
unsafe impl UapiPod for KvmVcpuEvents {}

fn uapi_as_bytes<T: UapiPod>(val: &T) -> &[u8] {
    // SAFETY: `T: UapiPod` is a `#[repr(C)]` type with no uninitialized
    // padding bytes; `val` is valid for `size_of::<T>()` bytes and `u8` has
    // alignment 1.
    unsafe { core::slice::from_raw_parts((&raw const *val).cast::<u8>(), size_of::<T>()) }
}

fn uapi_from_bytes<T: UapiPod>(bytes: &[u8]) -> Result<T, PlatformError> {
    if bytes.len() != size_of::<T>() {
        return Err(PlatformError::InvalidArgument);
    }
    let mut out = T::default();
    // SAFETY: `T: UapiPod` is `Copy` with every bit pattern valid and no
    // padding invariants; `bytes.len() == size_of::<T>()` and `bytes` and `out`
    // do not overlap.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (&raw mut out).cast::<u8>(), size_of::<T>());
    }
    Ok(out)
}

#[repr(C, align(16))]
struct AlignedRegBuf([u8; 256]);

pub(super) fn reg_size_bytes(id: u64) -> usize {
    let shift = ((id & KVM_REG_SIZE_MASK) >> KVM_REG_SIZE_SHIFT) as u32;
    1usize << shift
}

fn is_allowed_reg_id(id: u64) -> bool {
    if (id & KVM_REG_ARCH_MASK) != KVM_REG_ARM64 {
        return false;
    }
    let coproc = (id & KVM_REG_ARM_COPROC_MASK) >> KVM_REG_ARM_COPROC_SHIFT;
    matches!(
        coproc,
        KVM_REG_ARM_COPROC_CORE
            | KVM_REG_ARM_COPROC_DEMUX
            | KVM_REG_ARM_COPROC_SYSREG
            | KVM_REG_ARM_COPROC_FW
            | KVM_REG_ARM_COPROC_FW_FEAT_BMAP
    )
}

pub(super) fn get_reg_list(vcpu_fd: RawFd) -> Result<Vec<u64>, PlatformError> {
    let mut hdr = [0u64; 1];
    let count = match kvm_ioctl(vcpu_fd, KVM_GET_REG_LIST, hdr.as_mut_ptr() as c_long) {
        Ok(_) | Err(E2BIG) => usize::try_from(hdr[0]).map_err(|_| PlatformError::Unsupported)?,
        Err(err) => return Err(errno_to_platform_error(err)),
    };
    let mut buf = vec![0u64; 1 + count];
    buf[0] = hdr[0];
    kvm_ioctl(vcpu_fd, KVM_GET_REG_LIST, buf.as_mut_ptr() as c_long)
        .map_err(errno_to_platform_error)?;
    let actual = usize::try_from(buf[0])
        .map_err(|_| PlatformError::Unsupported)?
        .min(count);
    Ok(buf[1..1 + actual].to_vec())
}

pub(super) fn get_one_reg_bytes(
    vcpu_fd: RawFd,
    id: u64,
    size: usize,
) -> Result<Vec<u8>, PlatformError> {
    if size <= 256 {
        let mut buf = AlignedRegBuf([0u8; 256]);
        let req = KvmOneReg {
            id,
            addr: buf.0.as_mut_ptr() as usize as u64,
        };
        kvm_ioctl(vcpu_fd, KVM_GET_ONE_REG, (&raw const req) as c_long)
            .map_err(errno_to_platform_error)?;
        Ok(buf.0[..size].to_vec())
    } else {
        let mut words = vec![0u64; size.div_ceil(8)];
        let req = KvmOneReg {
            id,
            addr: words.as_mut_ptr() as usize as u64,
        };
        kvm_ioctl(vcpu_fd, KVM_GET_ONE_REG, (&raw const req) as c_long)
            .map_err(errno_to_platform_error)?;
        let mut out = Vec::with_capacity(size);
        for word in words {
            out.extend_from_slice(&word.to_ne_bytes());
        }
        out.truncate(size);
        Ok(out)
    }
}

fn set_one_reg_bytes(vcpu_fd: RawFd, id: u64, bytes: &[u8]) -> Result<(), PlatformError> {
    if bytes.len() <= 256 {
        let mut buf = AlignedRegBuf([0u8; 256]);
        buf.0[..bytes.len()].copy_from_slice(bytes);
        let req = KvmOneReg {
            id,
            addr: buf.0.as_ptr() as usize as u64,
        };
        kvm_ioctl(vcpu_fd, KVM_SET_ONE_REG, (&raw const req) as c_long)
            .map_err(errno_to_platform_error)?;
        Ok(())
    } else {
        let mut words = vec![0u64; bytes.len().div_ceil(8)];
        // SAFETY: `words` has at least `bytes.len()` bytes of writable storage and does not
        // overlap `bytes`.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                words.as_mut_ptr().cast::<u8>(),
                bytes.len(),
            );
        }
        let req = KvmOneReg {
            id,
            addr: words.as_ptr() as usize as u64,
        };
        kvm_ioctl(vcpu_fd, KVM_SET_ONE_REG, (&raw const req) as c_long)
            .map_err(errno_to_platform_error)?;
        Ok(())
    }
}

pub(super) fn get_one_reg_u64(vcpu_fd: RawFd, id: u64) -> Result<u64, PlatformError> {
    let mut val = 0u64;
    let req = KvmOneReg {
        id,
        addr: (&raw mut val) as usize as u64,
    };
    kvm_ioctl(vcpu_fd, KVM_GET_ONE_REG, (&raw const req) as c_long)
        .map_err(errno_to_platform_error)?;
    Ok(val)
}

pub(super) fn vgic_attr_mpidr(mpidr_el1: u64) -> u64 {
    let aff0_2 = mpidr_el1 & 0x00ff_ffff;
    let aff3 = (mpidr_el1 >> 32) & 0xff;
    (aff3 << 56) | (aff0_2 << 32)
}

pub(super) fn get_device_attr_u32(fd: RawFd, group: u32, attr: u64) -> Result<u32, PlatformError> {
    let mut val = 0u32;
    let req = KvmDeviceAttr {
        flags: 0,
        group,
        attr,
        addr: (&raw mut val) as usize as u64,
    };
    kvm_ioctl(fd, KVM_GET_DEVICE_ATTR, (&raw const req) as c_long)
        .map_err(errno_to_platform_error)?;
    Ok(val)
}

fn set_device_attr_u32(fd: RawFd, group: u32, attr: u64, val: u32) -> Result<(), PlatformError> {
    let req = KvmDeviceAttr {
        flags: 0,
        group,
        attr,
        addr: (&raw const val) as usize as u64,
    };
    kvm_ioctl(fd, KVM_SET_DEVICE_ATTR, (&raw const req) as c_long)
        .map_err(errno_to_platform_error)?;
    Ok(())
}

pub(super) fn get_device_attr_u64(fd: RawFd, group: u32, attr: u64) -> Result<u64, PlatformError> {
    let mut val = 0u64;
    let req = KvmDeviceAttr {
        flags: 0,
        group,
        attr,
        addr: (&raw mut val) as usize as u64,
    };
    kvm_ioctl(fd, KVM_GET_DEVICE_ATTR, (&raw const req) as c_long)
        .map_err(errno_to_platform_error)?;
    Ok(val)
}

fn set_device_attr_u64(fd: RawFd, group: u32, attr: u64, val: u64) -> Result<(), PlatformError> {
    let req = KvmDeviceAttr {
        flags: 0,
        group,
        attr,
        addr: (&raw const val) as usize as u64,
    };
    kvm_ioctl(fd, KVM_SET_DEVICE_ATTR, (&raw const req) as c_long)
        .map_err(errno_to_platform_error)?;
    Ok(())
}

fn get_device_attr_u64_pair(fd: RawFd, group: u32, attr: u64) -> Result<u64, PlatformError> {
    let lo = get_device_attr_u32(fd, group, attr)?;
    let hi = get_device_attr_u32(fd, group, attr + 4)?;
    Ok(u64::from(lo) | (u64::from(hi) << 32))
}

fn set_device_attr_u64_pair(
    fd: RawFd,
    group: u32,
    attr: u64,
    val: u64,
) -> Result<(), PlatformError> {
    set_device_attr_u32(fd, group, attr, val as u32)?;
    set_device_attr_u32(fd, group, attr + 4, (val >> 32) as u32)?;
    Ok(())
}

fn icc_ap_reg_count(icc_ctlr_el1: u64) -> Result<usize, PlatformError> {
    let pri_bits = ((icc_ctlr_el1 >> 8) & 0x7) + 1;
    match pri_bits {
        5 => Ok(1),
        6 => Ok(2),
        7 => Ok(4),
        _ => Err(PlatformError::InvalidArgument),
    }
}

pub(super) fn encode_config(vm: &Arm64VmConfig, vcpus: &[Arm64VcpuConfig], out: &mut Vec<u8>) {
    out.extend_from_slice(CONFIG_MAGIC);
    out.push(vm.ipa_bits);
    out.extend_from_slice(&vm.gic_dist_addr.to_le_bytes());
    out.extend_from_slice(&vm.gic_redist_addr.to_le_bytes());
    let count = u32::try_from(vcpus.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&count.to_le_bytes());
}

pub(super) fn decode_config(
    bytes: &[u8],
) -> Result<(Arm64VmConfig, Vec<Arm64VcpuConfig>), PlatformError> {
    if bytes.len() != CONFIG_LEN || &bytes[0..8] != CONFIG_MAGIC {
        return Err(PlatformError::InvalidArgument);
    }
    let ipa_bits = bytes[8];
    if ipa_bits < 32 {
        return Err(PlatformError::InvalidArgument);
    }
    let gic_dist_addr = u64::from_le_bytes([
        bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15], bytes[16],
    ]);
    let gic_redist_addr = u64::from_le_bytes([
        bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23], bytes[24],
    ]);
    let count = usize::try_from(u32::from_le_bytes([
        bytes[25], bytes[26], bytes[27], bytes[28],
    ]))
    .map_err(|_| PlatformError::InvalidArgument)?;
    if count == 0 || count > MAX_VCPUS {
        return Err(PlatformError::InvalidArgument);
    }
    Ok((
        Arm64VmConfig {
            ipa_bits,
            gic_dist_addr,
            gic_redist_addr,
        },
        vec![Arm64VcpuConfig; count],
    ))
}

pub(super) fn flush_to_guest_ram(m: &Machine<Arm64>) -> Result<(), PlatformError> {
    let mut guards = Vec::with_capacity(m.vcpus.len());
    for vcpu in &m.vcpus {
        guards.push(vcpu.lock()?);
    }
    // This machine has no ITS, so the vGIC keeps nothing in guest RAM.
    Ok(())
}

fn push_section(out: &mut Vec<u8>, data: &[u8]) -> Result<(), PlatformError> {
    let len = u32::try_from(data.len()).map_err(|_| PlatformError::InvalidArgument)?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(data);
    Ok(())
}

fn push_uapi_section<T: UapiPod>(out: &mut Vec<u8>, val: &T) -> Result<(), PlatformError> {
    push_section(out, uapi_as_bytes(val))
}

struct GicDistState {
    iidr: u32,
    ctlr: u32,
    statusr: u32,
    igroupr: [u32; SPI_WORDS],
    isenabler: [u32; SPI_WORDS],
    ispendr: [u32; SPI_WORDS],
    isactiver: [u32; SPI_WORDS],
    ipriorityr: [u32; SPI_PRIO_REGS],
    icfgr: [u32; SPI_CFG_REGS],
    irouter: [u64; SPI_ROUTER_REGS],
}

struct GicRedistState {
    ctlr: u32,
    statusr: u32,
    waker: u32,
    propbaser: u64,
    pendbaser: u64,
    igroupr0: u32,
    isenabler0: u32,
    ispendr0: u32,
    isactiver0: u32,
    ipriorityr: [u32; REDIST_PRIO_REGS],
    icfgr0: u32,
    icfgr1: u32,
}

struct GicCpuSysregsState {
    sre: u64,
    ctlr: u64,
    igrpen0: u64,
    igrpen1: u64,
    pmr: u64,
    bpr0: u64,
    bpr1: u64,
    ap0r: Vec<u64>,
    ap1r: Vec<u64>,
}

struct GicLineLevelsState {
    ppi_levels: Vec<u32>,
    spi_levels: [u32; SPI_WORDS],
}

struct SavedReg {
    id: u64,
    value: Vec<u8>,
}

struct DecodedVcpuState {
    mp_state: KvmMpState,
    events: KvmVcpuEvents,
    regs: Vec<SavedReg>,
}

struct DecodedState {
    vcpus: Vec<DecodedVcpuState>,
    gic_dist: GicDistState,
    gic_redists: Vec<GicRedistState>,
    gic_cpu_sysregs: Vec<GicCpuSysregsState>,
    gic_line_levels: GicLineLevelsState,
}

fn read_gic_dist(gic_fd: RawFd) -> Result<GicDistState, PlatformError> {
    let iidr = get_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_IIDR)?;
    let ctlr = get_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_CTLR)?;
    let statusr = get_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_STATUSR)?;

    let mut igroupr = [0u32; SPI_WORDS];
    let mut isenabler = [0u32; SPI_WORDS];
    let mut ispendr = [0u32; SPI_WORDS];
    let mut isactiver = [0u32; SPI_WORDS];
    for i in 0..SPI_WORDS {
        let word_off = u64::try_from((i + 1) * 4).map_err(|_| PlatformError::InvalidArgument)?;
        igroupr[i] = get_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_IGROUPR + word_off,
        )?;
        isenabler[i] = get_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ISENABLER + word_off,
        )?;
        ispendr[i] = get_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ISPENDR + word_off,
        )?;
        isactiver[i] = get_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ISACTIVER + word_off,
        )?;
    }

    let mut ipriorityr = [0u32; SPI_PRIO_REGS];
    for (i, slot) in ipriorityr.iter_mut().enumerate() {
        let off = GICD_IPRIORITYR + ((8 + i) * 4) as u64;
        *slot = get_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off)?;
    }

    let mut icfgr = [0u32; SPI_CFG_REGS];
    for (i, slot) in icfgr.iter_mut().enumerate() {
        let off = GICD_ICFGR + ((2 + i) * 4) as u64;
        *slot = get_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off)?;
    }

    let mut irouter = [0u64; SPI_ROUTER_REGS];
    for (i, slot) in irouter.iter_mut().enumerate() {
        let intid = 32 + i as u64;
        *slot = get_device_attr_u64_pair(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_IROUTER + intid * 8,
        )?;
    }

    Ok(GicDistState {
        iidr,
        ctlr,
        statusr,
        igroupr,
        isenabler,
        ispendr,
        isactiver,
        ipriorityr,
        icfgr,
        irouter,
    })
}

fn read_gic_redist(gic_fd: RawFd, mpidr_attr: u64) -> Result<GicRedistState, PlatformError> {
    let ctlr = get_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_CTLR,
    )?;
    let statusr = get_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_STATUSR,
    )?;
    let waker = get_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_WAKER,
    )?;
    let propbaser = get_device_attr_u64_pair(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_PROPBASER,
    )?;
    let pendbaser = get_device_attr_u64_pair(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_PENDBASER,
    )?;

    let igroupr0 = get_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_IGROUPR0,
    )?;
    let isenabler0 = get_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ISENABLER0,
    )?;
    let ispendr0 = get_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ISPENDR0,
    )?;
    let isactiver0 = get_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ISACTIVER0,
    )?;

    let mut ipriorityr = [0u32; REDIST_PRIO_REGS];
    for (i, slot) in ipriorityr.iter_mut().enumerate() {
        let off = GICR_IPRIORITYR0 + (i * 4) as u64;
        *slot = get_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_attr | off)?;
    }

    let icfgr0 = get_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ICFGR0,
    )?;
    let icfgr1 = get_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ICFGR1,
    )?;

    Ok(GicRedistState {
        ctlr,
        statusr,
        waker,
        propbaser,
        pendbaser,
        igroupr0,
        isenabler0,
        ispendr0,
        isactiver0,
        ipriorityr,
        icfgr0,
        icfgr1,
    })
}

fn read_gic_cpu_sysregs(
    gic_fd: RawFd,
    mpidr_attr: u64,
) -> Result<GicCpuSysregsState, PlatformError> {
    let sre = get_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_SRE_EL1,
    )?;
    let ctlr = get_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_CTLR_EL1,
    )?;
    let igrpen0 = get_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_IGRPEN0_EL1,
    )?;
    let igrpen1 = get_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_IGRPEN1_EL1,
    )?;
    let pmr = get_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_PMR_EL1,
    )?;
    let bpr0 = get_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_BPR0_EL1,
    )?;
    let bpr1 = get_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_BPR1_EL1,
    )?;

    let ap_count = icc_ap_reg_count(ctlr)?;
    let mut ap0r = Vec::with_capacity(ap_count);
    let mut ap1r = Vec::with_capacity(ap_count);
    for &instr in &ICC_AP0R_EL1[..ap_count] {
        ap0r.push(get_device_attr_u64(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
            mpidr_attr | instr,
        )?);
    }
    for &instr in &ICC_AP1R_EL1[..ap_count] {
        ap1r.push(get_device_attr_u64(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
            mpidr_attr | instr,
        )?);
    }

    Ok(GicCpuSysregsState {
        sre,
        ctlr,
        igrpen0,
        igrpen1,
        pmr,
        bpr0,
        bpr1,
        ap0r,
        ap1r,
    })
}

fn read_gic_line_levels(
    gic_fd: RawFd,
    mpidr_attrs: &[u64],
) -> Result<GicLineLevelsState, PlatformError> {
    let info = VGIC_LEVEL_INFO_LINE_LEVEL << KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT;
    let mut ppi_levels = Vec::with_capacity(mpidr_attrs.len());
    for &mpidr_attr in mpidr_attrs {
        ppi_levels.push(get_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
            mpidr_attr | info,
        )?);
    }
    let spi_mpidr = mpidr_attrs[0];
    let mut spi_levels = [0u32; SPI_WORDS];
    for (i, slot) in spi_levels.iter_mut().enumerate() {
        let intid = ((i + 1) * 32) as u64;
        *slot = get_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
            spi_mpidr | info | intid,
        )?;
    }
    Ok(GicLineLevelsState {
        ppi_levels,
        spi_levels,
    })
}

fn encode_gic_dist(dist: &GicDistState, out: &mut Vec<u8>) -> Result<(), PlatformError> {
    let mut sec = Vec::with_capacity(948);
    sec.extend_from_slice(&dist.iidr.to_le_bytes());
    sec.extend_from_slice(&dist.ctlr.to_le_bytes());
    sec.extend_from_slice(&dist.statusr.to_le_bytes());
    for v in dist.igroupr {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    for v in dist.isenabler {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    for v in dist.ispendr {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    for v in dist.isactiver {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    for v in dist.ipriorityr {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    for v in dist.icfgr {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    for v in dist.irouter {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    push_section(out, &sec)
}

fn encode_gic_redist(redist: &GicRedistState, out: &mut Vec<u8>) -> Result<(), PlatformError> {
    let mut sec = Vec::with_capacity(84);
    sec.extend_from_slice(&redist.ctlr.to_le_bytes());
    sec.extend_from_slice(&redist.statusr.to_le_bytes());
    sec.extend_from_slice(&redist.waker.to_le_bytes());
    sec.extend_from_slice(&redist.propbaser.to_le_bytes());
    sec.extend_from_slice(&redist.pendbaser.to_le_bytes());
    sec.extend_from_slice(&redist.igroupr0.to_le_bytes());
    sec.extend_from_slice(&redist.isenabler0.to_le_bytes());
    sec.extend_from_slice(&redist.ispendr0.to_le_bytes());
    sec.extend_from_slice(&redist.isactiver0.to_le_bytes());
    for v in redist.ipriorityr {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    sec.extend_from_slice(&redist.icfgr0.to_le_bytes());
    sec.extend_from_slice(&redist.icfgr1.to_le_bytes());
    push_section(out, &sec)
}

fn encode_gic_cpu_sysregs(
    cpu: &GicCpuSysregsState,
    out: &mut Vec<u8>,
) -> Result<(), PlatformError> {
    let ap_count = u32::try_from(cpu.ap0r.len()).map_err(|_| PlatformError::InvalidArgument)?;
    let mut sec = Vec::with_capacity(7 * 8 + 4 + cpu.ap0r.len() * 16);
    sec.extend_from_slice(&cpu.sre.to_le_bytes());
    sec.extend_from_slice(&cpu.ctlr.to_le_bytes());
    sec.extend_from_slice(&cpu.igrpen0.to_le_bytes());
    sec.extend_from_slice(&cpu.igrpen1.to_le_bytes());
    sec.extend_from_slice(&cpu.pmr.to_le_bytes());
    sec.extend_from_slice(&cpu.bpr0.to_le_bytes());
    sec.extend_from_slice(&cpu.bpr1.to_le_bytes());
    sec.extend_from_slice(&ap_count.to_le_bytes());
    for &v in &cpu.ap0r {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    for &v in &cpu.ap1r {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    push_section(out, &sec)
}

fn encode_gic_line_levels(
    levels: &GicLineLevelsState,
    out: &mut Vec<u8>,
) -> Result<(), PlatformError> {
    let mut sec = Vec::with_capacity((levels.ppi_levels.len() + SPI_WORDS) * 4);
    for &v in &levels.ppi_levels {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    for v in levels.spi_levels {
        sec.extend_from_slice(&v.to_le_bytes());
    }
    push_section(out, &sec)
}

pub(super) fn save(m: &Machine<Arm64>, out: &mut Vec<u8>) -> Result<(), PlatformError> {
    let mut guards = Vec::with_capacity(m.vcpus.len());
    for vcpu in &m.vcpus {
        guards.push(vcpu.lock()?);
    }
    for (vcpu, guard) in m.vcpus.iter().zip(&guards) {
        if vcpu.has_run() && !guard.is_settled() {
            return Err(PlatformError::InvalidArgument);
        }
    }
    if m.vcpus.is_empty() || m.vcpus.len() != m.config.1.len() {
        return Err(PlatformError::InvalidArgument);
    }

    let start_len = out.len();
    let res = save_locked(m, &guards, out);
    if res.is_err() {
        out.truncate(start_len);
    }
    res
}

fn save_locked(
    m: &Machine<Arm64>,
    guards: &[VcpuGuard<'_>],
    out: &mut Vec<u8>,
) -> Result<(), PlatformError> {
    let mut vcpu_states = Vec::with_capacity(guards.len());
    let mut mpidr_attrs = Vec::with_capacity(guards.len());

    for guard in guards {
        let vcpu_fd = guard.as_raw_fd();

        let mut mp_state = KvmMpState::default();
        kvm_ioctl(vcpu_fd, KVM_GET_MP_STATE, (&raw mut mp_state) as c_long)
            .map_err(errno_to_platform_error)?;

        let mut events = KvmVcpuEvents::default();
        kvm_ioctl(vcpu_fd, KVM_GET_VCPU_EVENTS, (&raw mut events) as c_long)
            .map_err(errno_to_platform_error)?;

        let reg_ids = get_reg_list(vcpu_fd)?;
        let mut regs = Vec::with_capacity(reg_ids.len());
        for id in reg_ids {
            let size = reg_size_bytes(id);
            let value = get_one_reg_bytes(vcpu_fd, id, size)?;
            regs.push(SavedReg { id, value });
        }

        let mpidr = get_one_reg_u64(vcpu_fd, KVM_REG_ARM64_SYSREG_MPIDR_EL1)?;
        mpidr_attrs.push(vgic_attr_mpidr(mpidr));

        vcpu_states.push(DecodedVcpuState {
            mp_state,
            events,
            regs,
        });
    }

    let gic_fd = m.irqchip.as_raw_fd();
    let gic_dist = read_gic_dist(gic_fd)?;
    let mut gic_redists = Vec::with_capacity(mpidr_attrs.len());
    let mut gic_cpu_sysregs = Vec::with_capacity(mpidr_attrs.len());
    for &mpidr_attr in &mpidr_attrs {
        gic_redists.push(read_gic_redist(gic_fd, mpidr_attr)?);
        gic_cpu_sysregs.push(read_gic_cpu_sysregs(gic_fd, mpidr_attr)?);
    }
    let gic_line_levels = read_gic_line_levels(gic_fd, &mpidr_attrs)?;

    out.extend_from_slice(STATE_MAGIC);

    let mut cfg_bytes = Vec::with_capacity(CONFIG_LEN);
    encode_config(&m.config.0, &m.config.1, &mut cfg_bytes);
    push_section(out, &cfg_bytes)?;

    for vcpu in &vcpu_states {
        push_uapi_section(out, &vcpu.mp_state)?;
        push_uapi_section(out, &vcpu.events)?;

        let mut reg_sec = Vec::with_capacity(4 + vcpu.regs.len() * 20);
        let reg_count =
            u32::try_from(vcpu.regs.len()).map_err(|_| PlatformError::InvalidArgument)?;
        reg_sec.extend_from_slice(&reg_count.to_le_bytes());
        for reg in &vcpu.regs {
            let val_len =
                u32::try_from(reg.value.len()).map_err(|_| PlatformError::InvalidArgument)?;
            reg_sec.extend_from_slice(&reg.id.to_le_bytes());
            reg_sec.extend_from_slice(&val_len.to_le_bytes());
            reg_sec.extend_from_slice(&reg.value);
        }
        push_section(out, &reg_sec)?;
    }

    encode_gic_dist(&gic_dist, out)?;
    for (redist, cpu) in gic_redists.iter().zip(&gic_cpu_sysregs) {
        encode_gic_redist(redist, out)?;
        encode_gic_cpu_sysregs(cpu, out)?;
    }
    encode_gic_line_levels(&gic_line_levels, out)?;

    Ok(())
}

pub(super) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(super) fn read_exact(&mut self, n: usize) -> Result<&'a [u8], PlatformError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.buf.len() {
            return Err(PlatformError::InvalidArgument);
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub(super) fn read_u32(&mut self) -> Result<u32, PlatformError> {
        let b = self.read_exact(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, PlatformError> {
        let b = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_section(&mut self) -> Result<&'a [u8], PlatformError> {
        let len = usize::try_from(self.read_u32()?).map_err(|_| PlatformError::InvalidArgument)?;
        self.read_exact(len)
    }

    fn read_uapi<T: UapiPod>(&mut self) -> Result<T, PlatformError> {
        let sec = self.read_section()?;
        uapi_from_bytes(sec)
    }

    pub(super) fn finish(self) -> Result<(), PlatformError> {
        if self.pos != self.buf.len() {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(())
    }
}

fn decode_gic_dist(sec: &[u8]) -> Result<GicDistState, PlatformError> {
    let mut r = Reader::new(sec);
    let iidr = r.read_u32()?;
    let ctlr = r.read_u32()?;
    let statusr = r.read_u32()?;
    let mut igroupr = [0u32; SPI_WORDS];
    for slot in &mut igroupr {
        *slot = r.read_u32()?;
    }
    let mut isenabler = [0u32; SPI_WORDS];
    for slot in &mut isenabler {
        *slot = r.read_u32()?;
    }
    let mut ispendr = [0u32; SPI_WORDS];
    for slot in &mut ispendr {
        *slot = r.read_u32()?;
    }
    let mut isactiver = [0u32; SPI_WORDS];
    for slot in &mut isactiver {
        *slot = r.read_u32()?;
    }
    let mut ipriorityr = [0u32; SPI_PRIO_REGS];
    for slot in &mut ipriorityr {
        *slot = r.read_u32()?;
    }
    let mut icfgr = [0u32; SPI_CFG_REGS];
    for slot in &mut icfgr {
        *slot = r.read_u32()?;
    }
    let mut irouter = [0u64; SPI_ROUTER_REGS];
    for slot in &mut irouter {
        *slot = r.read_u64()?;
    }
    r.finish()?;
    Ok(GicDistState {
        iidr,
        ctlr,
        statusr,
        igroupr,
        isenabler,
        ispendr,
        isactiver,
        ipriorityr,
        icfgr,
        irouter,
    })
}

fn decode_gic_redist(sec: &[u8]) -> Result<GicRedistState, PlatformError> {
    let mut r = Reader::new(sec);
    let ctlr = r.read_u32()?;
    let statusr = r.read_u32()?;
    let waker = r.read_u32()?;
    let propbaser = r.read_u64()?;
    let pendbaser = r.read_u64()?;
    let igroupr0 = r.read_u32()?;
    let isenabler0 = r.read_u32()?;
    let ispendr0 = r.read_u32()?;
    let isactiver0 = r.read_u32()?;
    let mut ipriorityr = [0u32; REDIST_PRIO_REGS];
    for slot in &mut ipriorityr {
        *slot = r.read_u32()?;
    }
    let icfgr0 = r.read_u32()?;
    let icfgr1 = r.read_u32()?;
    r.finish()?;
    Ok(GicRedistState {
        ctlr,
        statusr,
        waker,
        propbaser,
        pendbaser,
        igroupr0,
        isenabler0,
        ispendr0,
        isactiver0,
        ipriorityr,
        icfgr0,
        icfgr1,
    })
}

fn decode_gic_cpu_sysregs(sec: &[u8]) -> Result<GicCpuSysregsState, PlatformError> {
    let mut r = Reader::new(sec);
    let sre = r.read_u64()?;
    let ctlr = r.read_u64()?;
    let igrpen0 = r.read_u64()?;
    let igrpen1 = r.read_u64()?;
    let pmr = r.read_u64()?;
    let bpr0 = r.read_u64()?;
    let bpr1 = r.read_u64()?;
    let ap_count = usize::try_from(r.read_u32()?).map_err(|_| PlatformError::InvalidArgument)?;
    if ap_count != icc_ap_reg_count(ctlr)? {
        return Err(PlatformError::InvalidArgument);
    }
    let mut ap0r = Vec::with_capacity(ap_count);
    for _ in 0..ap_count {
        ap0r.push(r.read_u64()?);
    }
    let mut ap1r = Vec::with_capacity(ap_count);
    for _ in 0..ap_count {
        ap1r.push(r.read_u64()?);
    }
    r.finish()?;
    Ok(GicCpuSysregsState {
        sre,
        ctlr,
        igrpen0,
        igrpen1,
        pmr,
        bpr0,
        bpr1,
        ap0r,
        ap1r,
    })
}

fn decode_gic_line_levels(
    sec: &[u8],
    vcpu_count: usize,
) -> Result<GicLineLevelsState, PlatformError> {
    let mut r = Reader::new(sec);
    let mut ppi_levels = Vec::with_capacity(vcpu_count);
    for _ in 0..vcpu_count {
        ppi_levels.push(r.read_u32()?);
    }
    let mut spi_levels = [0u32; SPI_WORDS];
    for slot in &mut spi_levels {
        *slot = r.read_u32()?;
    }
    r.finish()?;
    Ok(GicLineLevelsState {
        ppi_levels,
        spi_levels,
    })
}

fn decode_state(
    state: &[u8],
    expected_config: &(Arm64VmConfig, Vec<Arm64VcpuConfig>),
) -> Result<DecodedState, PlatformError> {
    let mut r = Reader::new(state);
    if r.read_exact(8)? != STATE_MAGIC {
        return Err(PlatformError::InvalidArgument);
    }

    let cfg_sec = r.read_section()?;
    let cfg = decode_config(cfg_sec)?;
    if cfg != *expected_config {
        return Err(PlatformError::InvalidArgument);
    }

    let vcpu_count = cfg.1.len();
    let mut vcpus = Vec::with_capacity(vcpu_count);
    for _ in 0..vcpu_count {
        let mp_state = r.read_uapi::<KvmMpState>()?;
        let events = r.read_uapi::<KvmVcpuEvents>()?;

        let reg_sec = r.read_section()?;
        let mut rr = Reader::new(reg_sec);
        let reg_count =
            usize::try_from(rr.read_u32()?).map_err(|_| PlatformError::InvalidArgument)?;
        let mut regs = Vec::with_capacity(reg_count.min(reg_sec.len() / 12));
        for _ in 0..reg_count {
            let id = rr.read_u64()?;
            if !is_allowed_reg_id(id) {
                return Err(PlatformError::InvalidArgument);
            }
            let val_len =
                usize::try_from(rr.read_u32()?).map_err(|_| PlatformError::InvalidArgument)?;
            if val_len != reg_size_bytes(id) {
                return Err(PlatformError::InvalidArgument);
            }
            let value = rr.read_exact(val_len)?.to_vec();
            regs.push(SavedReg { id, value });
        }
        rr.finish()?;

        vcpus.push(DecodedVcpuState {
            mp_state,
            events,
            regs,
        });
    }

    let gic_dist = decode_gic_dist(r.read_section()?)?;
    let mut gic_redists = Vec::with_capacity(vcpu_count);
    let mut gic_cpu_sysregs = Vec::with_capacity(vcpu_count);
    for _ in 0..vcpu_count {
        gic_redists.push(decode_gic_redist(r.read_section()?)?);
        gic_cpu_sysregs.push(decode_gic_cpu_sysregs(r.read_section()?)?);
    }
    let gic_line_levels = decode_gic_line_levels(r.read_section()?, vcpu_count)?;

    r.finish()?;
    Ok(DecodedState {
        vcpus,
        gic_dist,
        gic_redists,
        gic_cpu_sysregs,
        gic_line_levels,
    })
}

fn write_gic_dist(gic_fd: RawFd, dist: &GicDistState) -> Result<(), PlatformError> {
    // Set GICD_IIDR first so KVM aligns uaccess behavior with the saved ABI revision.
    set_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_IIDR, dist.iidr)?;
    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
        GICD_STATUSR,
        dist.statusr,
    )?;

    for (i, &val) in dist.igroupr.iter().enumerate() {
        let word_off = ((i + 1) * 4) as u64;
        set_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_IGROUPR + word_off,
            val,
        )?;
    }
    for (i, &val) in dist.icfgr.iter().enumerate() {
        let off = GICD_ICFGR + ((2 + i) * 4) as u64;
        set_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }
    for (i, &val) in dist.ipriorityr.iter().enumerate() {
        let off = GICD_IPRIORITYR + ((8 + i) * 4) as u64;
        set_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }
    for (i, &val) in dist.irouter.iter().enumerate() {
        let intid = 32 + i as u64;
        set_device_attr_u64_pair(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_IROUTER + intid * 8,
            val,
        )?;
    }
    // Restore GICD_CTLR before ISENABLER/ISPENDR/ISACTIVER: KVM's vgic_target_oracle returns NULL
    // while dist->enabled is false, so writing ISPENDR before GICD_CTLR drops pending SPIs from ap_list.
    set_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_CTLR, dist.ctlr)?;
    for i in 0..SPI_WORDS {
        let word_off = ((i + 1) * 4) as u64;
        set_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ISENABLER + word_off,
            dist.isenabler[i],
        )?;
        set_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ISPENDR + word_off,
            dist.ispendr[i],
        )?;
        set_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ISACTIVER + word_off,
            dist.isactiver[i],
        )?;
    }

    Ok(())
}

fn write_gic_redist(
    gic_fd: RawFd,
    mpidr_attr: u64,
    redist: &GicRedistState,
) -> Result<(), PlatformError> {
    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_STATUSR,
        redist.statusr,
    )?;
    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_WAKER,
        redist.waker,
    )?;
    // PROPBASER and PENDBASER must be written before GICR_CTLR enables LPIs.
    // Skip writing a zero PROPBASER on a fresh vGIC: KVM sanitises a written 0 to 0x180 (RaWaWb).
    if redist.propbaser != 0 {
        set_device_attr_u64_pair(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
            mpidr_attr | GICR_PROPBASER,
            redist.propbaser,
        )?;
    }
    set_device_attr_u64_pair(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_PENDBASER,
        redist.pendbaser,
    )?;
    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_CTLR,
        redist.ctlr,
    )?;

    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_IGROUPR0,
        redist.igroupr0,
    )?;
    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ICFGR0,
        redist.icfgr0,
    )?;
    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ICFGR1,
        redist.icfgr1,
    )?;
    for (i, &val) in redist.ipriorityr.iter().enumerate() {
        let off = GICR_IPRIORITYR0 + (i * 4) as u64;
        set_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
            mpidr_attr | off,
            val,
        )?;
    }
    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ISENABLER0,
        redist.isenabler0,
    )?;
    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ISPENDR0,
        redist.ispendr0,
    )?;
    set_device_attr_u32(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ISACTIVER0,
        redist.isactiver0,
    )?;
    Ok(())
}

fn write_gic_cpu_sysregs(
    gic_fd: RawFd,
    mpidr_attr: u64,
    cpu: &GicCpuSysregsState,
) -> Result<(), PlatformError> {
    set_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_SRE_EL1,
        cpu.sre,
    )?;
    set_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_CTLR_EL1,
        cpu.ctlr,
    )?;
    set_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_PMR_EL1,
        cpu.pmr,
    )?;
    set_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_BPR0_EL1,
        cpu.bpr0,
    )?;
    set_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_BPR1_EL1,
        cpu.bpr1,
    )?;
    for (&instr, &val) in ICC_AP0R_EL1.iter().zip(&cpu.ap0r) {
        set_device_attr_u64(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
            mpidr_attr | instr,
            val,
        )?;
    }
    for (&instr, &val) in ICC_AP1R_EL1.iter().zip(&cpu.ap1r) {
        set_device_attr_u64(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
            mpidr_attr | instr,
            val,
        )?;
    }
    set_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_IGRPEN0_EL1,
        cpu.igrpen0,
    )?;
    set_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_IGRPEN1_EL1,
        cpu.igrpen1,
    )?;
    Ok(())
}

fn write_gic_line_levels(
    gic_fd: RawFd,
    mpidr_attrs: &[u64],
    levels: &GicLineLevelsState,
) -> Result<(), PlatformError> {
    let info = VGIC_LEVEL_INFO_LINE_LEVEL << KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT;
    for (&mpidr_attr, &level) in mpidr_attrs.iter().zip(&levels.ppi_levels) {
        set_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
            mpidr_attr | info,
            level,
        )?;
    }
    let spi_mpidr = mpidr_attrs[0];
    for (i, &level) in levels.spi_levels.iter().enumerate() {
        let intid = ((i + 1) * 32) as u64;
        set_device_attr_u32(
            gic_fd,
            KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
            spi_mpidr | info | intid,
            level,
        )?;
    }
    Ok(())
}

/// Compare the saved vCPU register set against the destination's `KVM_GET_REG_LIST`
/// independent of kernel iteration order, matching [`super::machine_view::compare`].
fn reg_lists_match(saved: &[SavedReg], mut dest_ids: Vec<u64>) -> bool {
    if saved.len() != dest_ids.len() {
        return false;
    }
    let mut saved_ids: Vec<u64> = saved.iter().map(|r| r.id).collect();
    saved_ids.sort_unstable();
    dest_ids.sort_unstable();
    saved_ids.windows(2).all(|w| w[0] != w[1]) && saved_ids == dest_ids
}

fn checked_restore_state<'a>(
    m: &'a Machine<Arm64>,
    state: &[u8],
) -> Result<(Vec<VcpuGuard<'a>>, DecodedState), PlatformError> {
    let mut guards = Vec::with_capacity(m.vcpus.len());
    for vcpu in &m.vcpus {
        guards.push(vcpu.lock()?);
    }
    if m.vcpus.iter().any(VcpuFd::has_run) {
        return Err(PlatformError::InvalidArgument);
    }
    if m.vcpus.is_empty() || m.vcpus.len() != m.config.1.len() {
        return Err(PlatformError::InvalidArgument);
    }

    let decoded = decode_state(state, &m.config)?;

    for (guard, vcpu_state) in guards.iter().zip(&decoded.vcpus) {
        let dest_ids = get_reg_list(guard.as_raw_fd())?;
        if !reg_lists_match(&vcpu_state.regs, dest_ids) {
            return Err(PlatformError::InvalidArgument);
        }
    }
    Ok((guards, decoded))
}

pub(super) fn prepare_restore(m: &Machine<Arm64>, state: &[u8]) -> Result<(), MachineRestoreError> {
    drop(checked_restore_state(m, state)?);
    Ok(())
}

/// An error after the blob has been validated leaves the machine partly restored; discard it.
pub(super) fn restore(m: &Machine<Arm64>, state: &[u8]) -> Result<(), PlatformError> {
    let (guards, decoded) = checked_restore_state(m, state)?;
    let mut mpidr_attrs = Vec::with_capacity(guards.len());
    for guard in &guards {
        let mpidr = get_one_reg_u64(guard.as_raw_fd(), KVM_REG_ARM64_SYSREG_MPIDR_EL1)?;
        mpidr_attrs.push(vgic_attr_mpidr(mpidr));
    }

    for (guard, vcpu_state) in guards.iter().zip(&decoded.vcpus) {
        let vcpu_fd = guard.as_raw_fd();
        let mut deferred: [Option<&[u8]>; DEFERRED_TIMER_REGS.len()] =
            [None; DEFERRED_TIMER_REGS.len()];

        for reg in &vcpu_state.regs {
            if let Some(pos) = DEFERRED_TIMER_REGS.iter().position(|&id| id == reg.id) {
                deferred[pos] = Some(&reg.value);
                continue;
            }
            set_one_reg_bytes(vcpu_fd, reg.id, &reg.value)?;
        }
        for (&id, val) in DEFERRED_TIMER_REGS.iter().zip(deferred) {
            if let Some(bytes) = val {
                set_one_reg_bytes(vcpu_fd, id, bytes)?;
            }
        }

        kvm_ioctl(
            vcpu_fd,
            KVM_SET_VCPU_EVENTS,
            (&raw const vcpu_state.events) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        kvm_ioctl(
            vcpu_fd,
            KVM_SET_MP_STATE,
            (&raw const vcpu_state.mp_state) as c_long,
        )
        .map_err(errno_to_platform_error)?;
    }

    let gic_fd = m.irqchip.as_raw_fd();
    write_gic_dist(gic_fd, &decoded.gic_dist)?;
    for (&mpidr_attr, redist) in mpidr_attrs.iter().zip(&decoded.gic_redists) {
        write_gic_redist(gic_fd, mpidr_attr, redist)?;
    }
    for (&mpidr_attr, cpu) in mpidr_attrs.iter().zip(&decoded.gic_cpu_sysregs) {
        write_gic_cpu_sysregs(gic_fd, mpidr_attr, cpu)?;
    }
    write_gic_line_levels(gic_fd, &mpidr_attrs, &decoded.gic_line_levels)?;

    Ok(())
}

#[cfg(test)]
#[path = "machine_state_tests.rs"]
mod tests;
