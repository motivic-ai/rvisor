//! Linux arm64 KVM UAPI ioctl numbers, capability IDs, register IDs, and ABI structures.

use core::ffi::c_long;

// Capability IDs (`include/uapi/linux/kvm.h`).
pub(super) const KVM_CAP_IRQFD: c_long = 32;
pub(super) const KVM_CAP_IOEVENTFD: c_long = 36;
pub(super) const KVM_CAP_MAX_VCPUS: c_long = 66;
pub(super) const KVM_CAP_ARM_PSCI_0_2: c_long = 102;
pub(super) const KVM_CAP_ARM_VM_IPA_SIZE: c_long = 165;
pub(super) const KVM_CAP_ARM_NISV_TO_USER: c_long = 177;
pub(super) const KVM_CAP_ARM_INJECT_EXT_DABT: c_long = 178;

// Ioctl numbers (`include/uapi/linux/kvm.h`, `arch/arm64/include/uapi/asm/kvm.h`).
pub(super) const KVM_GET_VCPU_EVENTS: c_long = 0x8040_ae9f;
pub(super) const KVM_SET_VCPU_EVENTS: c_long = 0x4040_aea0;
pub(super) const KVM_GET_ONE_REG: c_long = 0x4010_aeab;
pub(super) const KVM_SET_ONE_REG: c_long = 0x4010_aeac;
pub(super) const KVM_ARM_VCPU_INIT: c_long = 0x4020_aeae;
pub(super) const KVM_ARM_PREFERRED_TARGET: c_long = 0x8020_aeaf;
pub(super) const KVM_GET_REG_LIST: c_long = 0xc008_aeb0;
pub(super) const KVM_CREATE_DEVICE: c_long = 0xc00c_aee0;
pub(super) const KVM_GET_DEVICE_ATTR: c_long = 0x4018_aee2;

// Feature bit indices in `kvm_vcpu_init.features[0]`.
pub(super) const KVM_ARM_VCPU_POWER_OFF: u32 = 0;
pub(super) const KVM_ARM_VCPU_PSCI_0_2: u32 = 2;

// vGICv3 device creation and attributes.
pub(super) const KVM_DEV_TYPE_ARM_VGIC_V3: u32 = 7;
pub(super) const KVM_DEV_ARM_VGIC_GRP_ADDR: u32 = 0;
pub(super) const KVM_DEV_ARM_VGIC_GRP_DIST_REGS: u32 = 1;
pub(super) const KVM_DEV_ARM_VGIC_GRP_NR_IRQS: u32 = 3;
pub(super) const KVM_DEV_ARM_VGIC_GRP_CTRL: u32 = 4;
pub(super) const KVM_DEV_ARM_VGIC_GRP_REDIST_REGS: u32 = 5;
pub(super) const KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS: u32 = 6;
pub(super) const KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO: u32 = 7;
pub(super) const KVM_VGIC_V3_ADDR_TYPE_DIST: u64 = 2;
pub(super) const KVM_VGIC_V3_ADDR_TYPE_REDIST: u64 = 3;
pub(super) const KVM_DEV_ARM_VGIC_CTRL_INIT: u64 = 0;
pub(super) const KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT: u32 = 10;
pub(super) const VGIC_LEVEL_INFO_LINE_LEVEL: u64 = 0;

// GICv3 distributor register offsets (`KVM_DEV_ARM_VGIC_GRP_DIST_REGS`).
pub(super) const GICD_CTLR: u64 = 0x0000;
pub(super) const GICD_TYPER: u64 = 0x0004;
pub(super) const GICD_IIDR: u64 = 0x0008;
pub(super) const GICD_TYPER2: u64 = 0x000c;
pub(super) const GICD_STATUSR: u64 = 0x0010;
pub(super) const GICD_IGROUPR: u64 = 0x0080;
pub(super) const GICD_ISENABLER: u64 = 0x0100;
pub(super) const GICD_ICENABLER: u64 = 0x0180;
pub(super) const GICD_ISPENDR: u64 = 0x0200;
pub(super) const GICD_ICPENDR: u64 = 0x0280;
pub(super) const GICD_ISACTIVER: u64 = 0x0300;
pub(super) const GICD_ICACTIVER: u64 = 0x0380;
pub(super) const GICD_IPRIORITYR: u64 = 0x0400;
pub(super) const GICD_ICFGR: u64 = 0x0c00;
pub(super) const GICD_IROUTER: u64 = 0x6000;

// GICv3 redistributor register offsets (`KVM_DEV_ARM_VGIC_GRP_REDIST_REGS`).
pub(super) const GICR_CTLR: u64 = 0x0000;
pub(super) const GICR_STATUSR: u64 = 0x0010;
pub(super) const GICR_WAKER: u64 = 0x0014;
pub(super) const GICR_PROPBASER: u64 = 0x0070;
pub(super) const GICR_PENDBASER: u64 = 0x0078;
const GICR_SGI_BASE: u64 = 0x1_0000;
pub(super) const GICR_IGROUPR0: u64 = GICR_SGI_BASE + 0x0080;
pub(super) const GICR_ISENABLER0: u64 = GICR_SGI_BASE + 0x0100;
pub(super) const GICR_ICENABLER0: u64 = GICR_SGI_BASE + 0x0180;
pub(super) const GICR_ISPENDR0: u64 = GICR_SGI_BASE + 0x0200;
pub(super) const GICR_ICPENDR0: u64 = GICR_SGI_BASE + 0x0280;
pub(super) const GICR_ISACTIVER0: u64 = GICR_SGI_BASE + 0x0300;
pub(super) const GICR_ICACTIVER0: u64 = GICR_SGI_BASE + 0x0380;
pub(super) const GICR_IPRIORITYR0: u64 = GICR_SGI_BASE + 0x0400;
pub(super) const GICR_ICFGR0: u64 = GICR_SGI_BASE + 0x0c00;
pub(super) const GICR_ICFGR1: u64 = GICR_SGI_BASE + 0x0c04;

// GICv3 CPU-interface system register encodings (`KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS`).
const fn gic_sysreg_instr(op0: u64, op1: u64, crn: u64, crm: u64, op2: u64) -> u64 {
    ((op0 & 0x3) << 14)
        | ((op1 & 0x7) << 11)
        | ((crn & 0xf) << 7)
        | ((crm & 0xf) << 3)
        | (op2 & 0x7)
}

pub(super) const ICC_PMR_EL1: u64 = gic_sysreg_instr(3, 0, 4, 6, 0);
pub(super) const ICC_BPR0_EL1: u64 = gic_sysreg_instr(3, 0, 12, 8, 3);
pub(super) const ICC_AP0R_EL1: [u64; 4] = [
    gic_sysreg_instr(3, 0, 12, 8, 4),
    gic_sysreg_instr(3, 0, 12, 8, 5),
    gic_sysreg_instr(3, 0, 12, 8, 6),
    gic_sysreg_instr(3, 0, 12, 8, 7),
];
pub(super) const ICC_AP1R_EL1: [u64; 4] = [
    gic_sysreg_instr(3, 0, 12, 9, 0),
    gic_sysreg_instr(3, 0, 12, 9, 1),
    gic_sysreg_instr(3, 0, 12, 9, 2),
    gic_sysreg_instr(3, 0, 12, 9, 3),
];
pub(super) const ICC_BPR1_EL1: u64 = gic_sysreg_instr(3, 0, 12, 12, 3);
pub(super) const ICC_CTLR_EL1: u64 = gic_sysreg_instr(3, 0, 12, 12, 4);
pub(super) const ICC_SRE_EL1: u64 = gic_sysreg_instr(3, 0, 12, 12, 5);
pub(super) const ICC_IGRPEN0_EL1: u64 = gic_sysreg_instr(3, 0, 12, 12, 6);
pub(super) const ICC_IGRPEN1_EL1: u64 = gic_sysreg_instr(3, 0, 12, 12, 7);

// Register IDs (`arch/arm64/include/uapi/asm/kvm.h`).
pub(super) const KVM_REG_ARCH_MASK: u64 = 0xff00_0000_0000_0000;
pub(super) const KVM_REG_ARM64: u64 = 0x6000_0000_0000_0000;
pub(super) const KVM_REG_SIZE_SHIFT: u32 = 52;
pub(super) const KVM_REG_SIZE_MASK: u64 = 0x00f0_0000_0000_0000;
pub(super) const KVM_REG_SIZE_U64: u64 = 0x0030_0000_0000_0000;

pub(super) const KVM_REG_ARM_COPROC_MASK: u64 = 0x0000_0000_0fff_0000;
pub(super) const KVM_REG_ARM_COPROC_SHIFT: u32 = 16;
pub(super) const KVM_REG_ARM_COPROC_CORE: u64 = 0x0010;
pub(super) const KVM_REG_ARM_COPROC_DEMUX: u64 = 0x0011;
pub(super) const KVM_REG_ARM_COPROC_SYSREG: u64 = 0x0013;
pub(super) const KVM_REG_ARM_COPROC_FW: u64 = 0x0014;
pub(super) const KVM_REG_ARM_COPROC_FW_FEAT_BMAP: u64 = 0x0016;

const KVM_REG_ARM_CORE: u64 = KVM_REG_ARM_COPROC_CORE << KVM_REG_ARM_COPROC_SHIFT;
const KVM_REG_ARM64_SYSREG: u64 = KVM_REG_ARM_COPROC_SYSREG << KVM_REG_ARM_COPROC_SHIFT;
const KVM_REG_ARM64_CORE_U64: u64 = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE;
pub(super) const KVM_REG_ARM64_SYSREG_U64: u64 =
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM64_SYSREG;

pub(super) const fn arm64_sys_reg(op0: u64, op1: u64, crn: u64, crm: u64, op2: u64) -> u64 {
    KVM_REG_ARM64_SYSREG_U64 | gic_sysreg_instr(op0, op1, crn, crm, op2)
}

pub(super) const KVM_REG_ARM64_CORE_X0: u64 = KVM_REG_ARM64_CORE_U64;
pub(super) const KVM_REG_ARM64_CORE_PC: u64 = KVM_REG_ARM64_CORE_U64 | (32 * 8 / 4);
pub(super) const KVM_REG_ARM64_SYSREG_MPIDR_EL1: u64 = arm64_sys_reg(3, 0, 0, 0, 5);
pub(super) const MPIDR_AFFINITY_MASK: u64 = 0x0000_00ff_00ff_ffff;

// Timer system registers (KVM UAPI historically swapped virtual CVAL and CNT encodings).
pub(super) const KVM_REG_ARM_TIMER_CTL: u64 = arm64_sys_reg(3, 3, 14, 3, 1);
pub(super) const KVM_REG_ARM_TIMER_CVAL: u64 = arm64_sys_reg(3, 3, 14, 0, 2);
pub(super) const KVM_REG_ARM_TIMER_CNT: u64 = arm64_sys_reg(3, 3, 14, 3, 2);
pub(super) const KVM_REG_ARM_PTIMER_CTL: u64 = arm64_sys_reg(3, 3, 14, 2, 1);
pub(super) const KVM_REG_ARM_PTIMER_CVAL: u64 = arm64_sys_reg(3, 3, 14, 2, 2);
pub(super) const KVM_REG_ARM_PTIMER_CNT: u64 = arm64_sys_reg(3, 3, 14, 0, 1);

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmVcpuInit {
    pub(super) target: u32,
    pub(super) features: [u32; 7],
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct KvmOneReg {
    pub(super) id: u64,
    pub(super) addr: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmCreateDevice {
    pub(super) dev_type: u32,
    pub(super) fd: u32,
    pub(super) flags: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmVcpuEvents {
    pub(super) serror_pending: u8,
    pub(super) serror_has_esr: u8,
    pub(super) ext_dabt_pending: u8,
    pub(super) pad: [u8; 5],
    pub(super) serror_esr: u64,
    pub(super) reserved: [u32; 12],
}

const _: () = {
    assert!(core::mem::size_of::<KvmVcpuInit>() == 32);
    assert!(core::mem::size_of::<KvmOneReg>() == 16);
    assert!(core::mem::size_of::<KvmCreateDevice>() == 12);
    assert!(core::mem::size_of::<KvmVcpuEvents>() == 64);
    assert!(KVM_REG_ARM64_SYSREG_MPIDR_EL1 == 0x6030_0000_0013_c005);
};
