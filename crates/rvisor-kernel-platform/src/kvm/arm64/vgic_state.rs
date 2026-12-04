//! Linux arm64 KVM vGICv3 device attribute helpers and state save/restore/encoding.

use core::ffi::c_long;
use std::os::fd::RawFd;

use rvisor_kernel_core::PlatformError;

use super::super::sys::{KVM_SET_DEVICE_ATTR, KvmDeviceAttr, errno_to_platform_error, kvm_ioctl};
use super::machine::SPI_COUNT;
use super::machine_state::{Reader, push_section};
use super::uapi::{
    GICD_CTLR, GICD_ICFGR, GICD_IGROUPR, GICD_IIDR, GICD_IPRIORITYR, GICD_IROUTER, GICD_ISACTIVER,
    GICD_ISENABLER, GICD_ISPENDR, GICD_STATUSR, GICR_CTLR, GICR_ICFGR0, GICR_ICFGR1, GICR_IGROUPR0,
    GICR_IPRIORITYR0, GICR_ISACTIVER0, GICR_ISENABLER0, GICR_ISPENDR0, GICR_PENDBASER,
    GICR_PROPBASER, GICR_STATUSR, GICR_WAKER, ICC_AP0R_EL1, ICC_AP1R_EL1, ICC_BPR0_EL1,
    ICC_BPR1_EL1, ICC_CTLR_EL1, ICC_IGRPEN0_EL1, ICC_IGRPEN1_EL1, ICC_PMR_EL1, ICC_SRE_EL1,
    KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS, KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
    KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
    KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT, KVM_GET_DEVICE_ATTR, VGIC_LEVEL_INFO_LINE_LEVEL,
};

pub(super) const SPI_WORDS: usize = (SPI_COUNT / 32) as usize;
pub(super) const SPI_PRIO_REGS: usize = (SPI_COUNT / 4) as usize;
pub(super) const SPI_CFG_REGS: usize = (SPI_COUNT / 16) as usize;
pub(super) const SPI_ROUTER_REGS: usize = SPI_COUNT as usize;
pub(super) const REDIST_PRIO_REGS: usize = 8;

pub(super) fn vgic_attr_mpidr(mpidr_el1: u64) -> u64 {
    let aff0_2 = mpidr_el1 & 0x00ff_ffff;
    let aff3 = (mpidr_el1 >> 32) & 0xff;
    (aff3 << 56) | (aff0_2 << 32)
}

pub(super) fn set_device_attr_raw(
    fd: RawFd,
    group: u32,
    attr: u64,
    addr: u64,
) -> Result<(), PlatformError> {
    let req = KvmDeviceAttr {
        flags: 0,
        group,
        attr,
        addr,
    };
    kvm_ioctl(fd, KVM_SET_DEVICE_ATTR, (&raw const req) as c_long)
        .map_err(errno_to_platform_error)?;
    Ok(())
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

pub(super) fn set_device_attr_u32(
    fd: RawFd,
    group: u32,
    attr: u64,
    val: u32,
) -> Result<(), PlatformError> {
    set_device_attr_raw(fd, group, attr, (&raw const val) as usize as u64)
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

pub(super) fn set_device_attr_u64(
    fd: RawFd,
    group: u32,
    attr: u64,
    val: u64,
) -> Result<(), PlatformError> {
    set_device_attr_raw(fd, group, attr, (&raw const val) as usize as u64)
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

pub(super) fn icc_ap_reg_count(icc_ctlr_el1: u64) -> Result<usize, PlatformError> {
    let pri_bits = ((icc_ctlr_el1 >> 8) & 0x7) + 1;
    match pri_bits {
        5 => Ok(1),
        6 => Ok(2),
        7 => Ok(4),
        _ => Err(PlatformError::InvalidArgument),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct GicDistState {
    pub(super) iidr: u32,
    pub(super) ctlr: u32,
    pub(super) statusr: u32,
    pub(super) igroupr: [u32; SPI_WORDS],
    pub(super) isenabler: [u32; SPI_WORDS],
    pub(super) ispendr: [u32; SPI_WORDS],
    pub(super) isactiver: [u32; SPI_WORDS],
    pub(super) ipriorityr: [u32; SPI_PRIO_REGS],
    pub(super) icfgr: [u32; SPI_CFG_REGS],
    pub(super) irouter: [u64; SPI_ROUTER_REGS],
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct GicRedistState {
    pub(super) ctlr: u32,
    pub(super) statusr: u32,
    pub(super) waker: u32,
    pub(super) propbaser: u64,
    pub(super) pendbaser: u64,
    pub(super) igroupr0: u32,
    pub(super) isenabler0: u32,
    pub(super) ispendr0: u32,
    pub(super) isactiver0: u32,
    pub(super) ipriorityr: [u32; REDIST_PRIO_REGS],
    pub(super) icfgr0: u32,
    pub(super) icfgr1: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct GicCpuSysregsState {
    pub(super) sre: u64,
    pub(super) ctlr: u64,
    pub(super) igrpen0: u64,
    pub(super) igrpen1: u64,
    pub(super) pmr: u64,
    pub(super) bpr0: u64,
    pub(super) bpr1: u64,
    pub(super) ap0r: Vec<u64>,
    pub(super) ap1r: Vec<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct GicLineLevelsState {
    pub(super) ppi_levels: Vec<u32>,
    pub(super) spi_levels: [u32; SPI_WORDS],
}

pub(super) fn read_gic_dist(gic_fd: RawFd) -> Result<GicDistState, PlatformError> {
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

pub(super) fn read_gic_redist(
    gic_fd: RawFd,
    mpidr_attr: u64,
) -> Result<GicRedistState, PlatformError> {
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

pub(super) fn read_gic_cpu_sysregs(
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

pub(super) fn read_gic_line_levels(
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

pub(super) fn encode_gic_dist(dist: &GicDistState, out: &mut Vec<u8>) -> Result<(), PlatformError> {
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

pub(super) fn encode_gic_redist(
    redist: &GicRedistState,
    out: &mut Vec<u8>,
) -> Result<(), PlatformError> {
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

pub(super) fn encode_gic_cpu_sysregs(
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

pub(super) fn encode_gic_line_levels(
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

pub(super) fn decode_gic_dist(sec: &[u8]) -> Result<GicDistState, PlatformError> {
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

pub(super) fn decode_gic_redist(sec: &[u8]) -> Result<GicRedistState, PlatformError> {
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

pub(super) fn decode_gic_cpu_sysregs(sec: &[u8]) -> Result<GicCpuSysregsState, PlatformError> {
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

pub(super) fn decode_gic_line_levels(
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

pub(super) fn write_gic_dist(gic_fd: RawFd, dist: &GicDistState) -> Result<(), PlatformError> {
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

pub(super) fn write_gic_redist(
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

pub(super) fn write_gic_cpu_sysregs(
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

pub(super) fn write_gic_line_levels(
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
