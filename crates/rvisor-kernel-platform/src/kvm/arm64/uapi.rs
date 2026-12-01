//! Linux arm64 KVM UAPI ioctl numbers, capability IDs, register IDs, and ABI structures.

use core::ffi::c_long;

// Capability IDs (`include/uapi/linux/kvm.h`).
pub(super) const KVM_CAP_IRQFD: c_long = 32;
pub(super) const KVM_CAP_IOEVENTFD: c_long = 36;
pub(super) const KVM_CAP_MAX_VCPUS: c_long = 66;
pub(super) const KVM_CAP_ARM_PSCI_0_2: c_long = 102;
pub(super) const KVM_CAP_ARM_VM_IPA_SIZE: c_long = 165;

// Ioctl numbers (`include/uapi/linux/kvm.h`, `arch/arm64/include/uapi/asm/kvm.h`).
pub(super) const KVM_GET_ONE_REG: c_long = 0x4010_aeab;
pub(super) const KVM_SET_ONE_REG: c_long = 0x4010_aeac;
pub(super) const KVM_ARM_VCPU_INIT: c_long = 0x4020_aeae;
pub(super) const KVM_ARM_PREFERRED_TARGET: c_long = 0x8020_aeaf;
pub(super) const KVM_CREATE_DEVICE: c_long = 0xc00c_aee0;

// Feature bit indices in `kvm_vcpu_init.features[0]`.
pub(super) const KVM_ARM_VCPU_POWER_OFF: u32 = 0;
pub(super) const KVM_ARM_VCPU_PSCI_0_2: u32 = 2;

// vGICv3 device creation and attributes.
pub(super) const KVM_DEV_TYPE_ARM_VGIC_V3: u32 = 7;
pub(super) const KVM_DEV_ARM_VGIC_GRP_ADDR: u32 = 0;
pub(super) const KVM_DEV_ARM_VGIC_GRP_NR_IRQS: u32 = 3;
pub(super) const KVM_DEV_ARM_VGIC_GRP_CTRL: u32 = 4;
pub(super) const KVM_VGIC_V3_ADDR_TYPE_DIST: u64 = 2;
pub(super) const KVM_VGIC_V3_ADDR_TYPE_REDIST: u64 = 3;
pub(super) const KVM_DEV_ARM_VGIC_CTRL_INIT: u64 = 0;

// Register IDs (`arch/arm64/include/uapi/asm/kvm.h`).
const KVM_REG_ARM64: u64 = 0x6000_0000_0000_0000;
const KVM_REG_SIZE_U64: u64 = 0x0030_0000_0000_0000;
const KVM_REG_ARM_CORE: u64 = 0x0000_0000_0010_0000;
const KVM_REG_ARM64_CORE_U64: u64 = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE;

pub(super) const KVM_REG_ARM64_CORE_X0: u64 = KVM_REG_ARM64_CORE_U64;
pub(super) const KVM_REG_ARM64_CORE_PC: u64 = KVM_REG_ARM64_CORE_U64 | (32 * 8 / 4);
pub(super) const KVM_REG_ARM64_SYSREG_MPIDR_EL1: u64 = 0x6030_0000_0013_c005;
pub(super) const MPIDR_AFFINITY_MASK: u64 = 0x0000_00ff_00ff_ffff;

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

const _: () = {
    assert!(core::mem::size_of::<KvmVcpuInit>() == 32);
    assert!(core::mem::size_of::<KvmOneReg>() == 16);
    assert!(core::mem::size_of::<KvmCreateDevice>() == 12);
};
