//! In-place vGICv3 W1C reset and restore helpers for arm64 KVM rollback (`#3163`).
//!
//! Unlike cold [`super::vgic_state::write_gic_dist`] / [`super::vgic_state::write_gic_redist`]
//! (which target a freshly created zeroed vGICv3), rolling back a live vGICv3 must
//! actively clear post-snapshot interrupt state before writing the W1S
//! `ISENABLER` / `ISPENDR` / `ISACTIVER` registers and level-triggered line levels.

use std::os::fd::RawFd;

use rvisor_kernel_core::PlatformError;

use super::uapi::{
    GICD_CTLR, GICD_ICACTIVER, GICD_ICENABLER, GICD_ICFGR, GICD_ICPENDR, GICD_IGROUPR, GICD_IIDR,
    GICD_IPRIORITYR, GICD_IROUTER, GICD_ISACTIVER, GICD_ISENABLER, GICD_ISPENDR, GICD_STATUSR,
    GICR_CTLR, GICR_ICACTIVER0, GICR_ICENABLER0, GICR_ICFGR0, GICR_ICFGR1, GICR_ICPENDR0,
    GICR_IGROUPR0, GICR_IPRIORITYR0, GICR_ISACTIVER0, GICR_ISENABLER0, GICR_ISPENDR0,
    GICR_PENDBASER, GICR_PROPBASER, GICR_STATUSR, GICR_WAKER, ICC_AP0R_EL1, ICC_AP1R_EL1,
    ICC_BPR0_EL1, ICC_BPR1_EL1, ICC_CTLR_EL1, ICC_IGRPEN0_EL1, ICC_IGRPEN1_EL1, ICC_PMR_EL1,
    ICC_SRE_EL1, KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS, KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
    KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
    KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT, VGIC_LEVEL_INFO_LINE_LEVEL,
};
use super::vgic_state::{
    GicCpuSysregsState, GicDistState, GicLineLevelsState, GicRedistState, SPI_WORDS,
    get_device_attr_u32, set_device_attr_u32, set_device_attr_u64,
};

/// Abstract vGICv3 device-attribute sink shared by live KVM rollback and
/// deterministic unit tests.
pub(super) trait GicDeviceOps {
    fn get_u32(&mut self, group: u32, attr: u64) -> Result<u32, PlatformError>;
    fn set_u32(&mut self, group: u32, attr: u64, val: u32) -> Result<(), PlatformError>;
    fn set_u64(&mut self, group: u32, attr: u64, val: u64) -> Result<(), PlatformError>;

    fn get_u64_pair(&mut self, group: u32, attr: u64) -> Result<u64, PlatformError> {
        let lo = self.get_u32(group, attr)?;
        let hi = self.get_u32(group, attr + 4)?;
        Ok(u64::from(lo) | (u64::from(hi) << 32))
    }

    fn set_u64_pair(&mut self, group: u32, attr: u64, val: u64) -> Result<(), PlatformError> {
        self.set_u32(group, attr, val as u32)?;
        self.set_u32(group, attr + 4, (val >> 32) as u32)?;
        Ok(())
    }
}

/// Live KVM vGICv3 device fd implementation of [`GicDeviceOps`].
pub(super) struct KvmGicOps(pub(super) RawFd);

impl GicDeviceOps for KvmGicOps {
    fn get_u32(&mut self, group: u32, attr: u64) -> Result<u32, PlatformError> {
        get_device_attr_u32(self.0, group, attr)
    }

    fn set_u32(&mut self, group: u32, attr: u64, val: u32) -> Result<(), PlatformError> {
        set_device_attr_u32(self.0, group, attr, val)
    }

    fn set_u64(&mut self, group: u32, attr: u64, val: u64) -> Result<(), PlatformError> {
        set_device_attr_u64(self.0, group, attr, val)
    }
}

/// Verify the live distributor `GICD_IIDR` matches the saved snapshot before any
/// rollback mutations begin.
pub(super) fn verify_gic_dist_iidr_with<G: GicDeviceOps>(
    gic: &mut G,
    dist: &GicDistState,
) -> Result<(), PlatformError> {
    let live_iidr = gic.get_u32(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_IIDR)?;
    if live_iidr != dist.iidr {
        return Err(PlatformError::InvalidArgument);
    }
    Ok(())
}

/// Pass 1 helper: disable Group 0 and Group 1 CPU-interface interrupt delivery
/// for one vCPU before resetting vCPU, timer, and vGIC state.
pub(super) fn disable_gic_cpu_enables_with<G: GicDeviceOps>(
    gic: &mut G,
    mpidr_attr: u64,
) -> Result<(), PlatformError> {
    gic.set_u64(
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_IGRPEN0_EL1,
        0,
    )?;
    gic.set_u64(
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_IGRPEN1_EL1,
        0,
    )?;
    Ok(())
}

/// Reset and restore the vGICv3 distributor in place on a live VM.
///
/// Disables `GICD_CTLR`, clears all SPI enable/pending/active bits via W1C
/// `GICD_IC*` registers, zeroes SPI input line levels, restores configuration
/// and `GICD_CTLR` (before W1S writes so KVM's `vgic_target_oracle` populates
/// `ap_list`), then restores W1S `GICD_IS*` registers.
pub(super) fn reset_and_write_gic_dist_with<G: GicDeviceOps>(
    gic: &mut G,
    dist: &GicDistState,
    spi_mpidr_attr: u64,
) -> Result<(), PlatformError> {
    gic.set_u32(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_CTLR, 0)?;

    for i in 0..SPI_WORDS {
        let word_off = ((i + 1) * 4) as u64;
        gic.set_u32(
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ICENABLER + word_off,
            u32::MAX,
        )?;
        gic.set_u32(
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ICPENDR + word_off,
            u32::MAX,
        )?;
        gic.set_u32(
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ICACTIVER + word_off,
            u32::MAX,
        )?;
    }

    let level_info = VGIC_LEVEL_INFO_LINE_LEVEL << KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT;
    for i in 0..SPI_WORDS {
        let intid = ((i + 1) * 32) as u64;
        gic.set_u32(
            KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
            spi_mpidr_attr | level_info | intid,
            0,
        )?;
    }

    gic.set_u32(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_STATUSR, dist.statusr)?;

    for (i, &val) in dist.igroupr.iter().enumerate() {
        let off = GICD_IGROUPR + ((i + 1) * 4) as u64;
        gic.set_u32(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }
    for (i, &val) in dist.icfgr.iter().enumerate() {
        let off = GICD_ICFGR + ((i + 2) * 4) as u64;
        gic.set_u32(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }
    for (i, &val) in dist.ipriorityr.iter().enumerate() {
        let off = GICD_IPRIORITYR + ((i + 8) * 4) as u64;
        gic.set_u32(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }
    for (i, &val) in dist.irouter.iter().enumerate() {
        let off = GICD_IROUTER + ((i + 32) * 8) as u64;
        gic.set_u64_pair(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, off, val)?;
    }

    // Restore GICD_CTLR before W1S ISENABLER/ISPENDR/ISACTIVER so KVM's
    // vgic_target_oracle sees enabled distributor groups and populates ap_list.
    gic.set_u32(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_CTLR, dist.ctlr)?;

    for i in 0..SPI_WORDS {
        let word_off = ((i + 1) * 4) as u64;
        gic.set_u32(
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ISENABLER + word_off,
            dist.isenabler[i],
        )?;
        gic.set_u32(
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ISPENDR + word_off,
            dist.ispendr[i],
        )?;
        gic.set_u32(
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            GICD_ISACTIVER + word_off,
            dist.isactiver[i],
        )?;
    }

    Ok(())
}

/// Reset and restore one vGICv3 redistributor in place on a live VM.
///
/// Disables `GICR_CTLR`, clears SGI/PPI enable/pending/active bits via W1C
/// `GICR_IC*0` registers, zeroes PPI line levels, restores configuration and
/// `GICR_CTLR`, then restores W1S `GICR_IS*0` registers.
pub(super) fn reset_and_write_gic_redist_with<G: GicDeviceOps>(
    gic: &mut G,
    mpidr_attr: u64,
    redist: &GicRedistState,
) -> Result<(), PlatformError> {
    gic.set_u32(KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_attr | GICR_CTLR, 0)?;
    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ICENABLER0,
        u32::MAX,
    )?;
    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ICPENDR0,
        u32::MAX,
    )?;
    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ICACTIVER0,
        u32::MAX,
    )?;

    let level_info = VGIC_LEVEL_INFO_LINE_LEVEL << KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT;
    gic.set_u32(KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, mpidr_attr | level_info, 0)?;

    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_STATUSR,
        redist.statusr,
    )?;
    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_WAKER,
        redist.waker,
    )?;

    // PROPBASER and PENDBASER must be written while GICR_CTLR.EnableLPIs == 0.
    // Skip writing 0 when already 0 so KVM does not sanitize 0 into 0x180 (RaWaWb).
    let live_propbaser = gic.get_u64_pair(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_PROPBASER,
    )?;
    if redist.propbaser != 0 || live_propbaser != 0 {
        gic.set_u64_pair(
            KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
            mpidr_attr | GICR_PROPBASER,
            redist.propbaser,
        )?;
    }
    gic.set_u64_pair(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_PENDBASER,
        redist.pendbaser,
    )?;
    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_CTLR,
        redist.ctlr,
    )?;

    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_IGROUPR0,
        redist.igroupr0,
    )?;
    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ICFGR0,
        redist.icfgr0,
    )?;
    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ICFGR1,
        redist.icfgr1,
    )?;
    for (i, &val) in redist.ipriorityr.iter().enumerate() {
        let off = GICR_IPRIORITYR0 + (i * 4) as u64;
        gic.set_u32(KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr_attr | off, val)?;
    }

    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ISENABLER0,
        redist.isenabler0,
    )?;
    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ISPENDR0,
        redist.ispendr0,
    )?;
    gic.set_u32(
        KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        mpidr_attr | GICR_ISACTIVER0,
        redist.isactiver0,
    )?;
    Ok(())
}

/// Restore vGICv3 CPU-interface system registers for one vCPU, re-enabling
/// `ICC_IGRPEN0_EL1` and `ICC_IGRPEN1_EL1` last.
pub(super) fn write_gic_cpu_sysregs_with<G: GicDeviceOps>(
    gic: &mut G,
    mpidr_attr: u64,
    cpu: &GicCpuSysregsState,
) -> Result<(), PlatformError> {
    gic.set_u64(
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_SRE_EL1,
        cpu.sre,
    )?;
    gic.set_u64(
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_CTLR_EL1,
        cpu.ctlr,
    )?;
    gic.set_u64(
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_PMR_EL1,
        cpu.pmr,
    )?;
    gic.set_u64(
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_BPR0_EL1,
        cpu.bpr0,
    )?;
    gic.set_u64(
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_BPR1_EL1,
        cpu.bpr1,
    )?;
    for (&instr, &val) in ICC_AP0R_EL1.iter().zip(&cpu.ap0r) {
        gic.set_u64(KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS, mpidr_attr | instr, val)?;
    }
    for (&instr, &val) in ICC_AP1R_EL1.iter().zip(&cpu.ap1r) {
        gic.set_u64(KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS, mpidr_attr | instr, val)?;
    }
    gic.set_u64(
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_IGRPEN0_EL1,
        cpu.igrpen0,
    )?;
    gic.set_u64(
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        mpidr_attr | ICC_IGRPEN1_EL1,
        cpu.igrpen1,
    )?;
    Ok(())
}

/// Restore authoritative PPI and SPI line levels at the end of Pass 4.
pub(super) fn write_gic_line_levels_with<G: GicDeviceOps>(
    gic: &mut G,
    mpidr_attrs: &[u64],
    levels: &GicLineLevelsState,
) -> Result<(), PlatformError> {
    let info = VGIC_LEVEL_INFO_LINE_LEVEL << KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT;
    for (&mpidr_attr, &level) in mpidr_attrs.iter().zip(&levels.ppi_levels) {
        gic.set_u32(KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, mpidr_attr | info, level)?;
    }
    let spi_mpidr = mpidr_attrs[0];
    for (i, &level) in levels.spi_levels.iter().enumerate() {
        let intid = ((i + 1) * 32) as u64;
        gic.set_u32(
            KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
            spi_mpidr | info | intid,
            level,
        )?;
    }
    Ok(())
}
