use std::sync::Arc;

use rvisor_kernel_core::Host;

use crate::host::{BackingRegistry, LinuxHost};

use super::super::super::guest_ram::GuestRam;
use super::super::super::machine::{DirtyPage, dirty_page_bytes};
use super::super::vgic_state::{get_device_attr_u64, set_device_attr_raw, set_device_attr_u64};
use super::*;

const TEST_RAM_GPA: u64 = 0x4000_0000;
const TEST_RAM_LEN: usize = 64 * 1024;
const TEST_VM_CFG: Arm64VmConfig = Arm64VmConfig {
    ipa_bits: 40,
    gic_dist_addr: 0x0800_0000,
    gic_redist_addr: 0x080a_0000,
    cpu_tag: None,
};

// ITS UAPI and GITS_BASER constants (kept test-only: product code has no ITS).
const KVM_DEV_TYPE_ARM_VGIC_ITS: u32 = 8;
const KVM_VGIC_ITS_ADDR_TYPE: u64 = 4;
const KVM_DEV_ARM_VGIC_GRP_ITS_REGS: u32 = 8;
const KVM_DEV_ARM_ITS_SAVE_TABLES: u64 = 1;
const TEST_ITS_ADDR: u64 = 0x0810_0000;
const GITS_BASER_COLL_OFFSET: u64 = 0x0108;
const GITS_BASER_VALID: u64 = 1u64 << 63;
const GITS_BASER_TYPE_SHIFT: u32 = 56;
const GITS_BASER_TYPE_MASK: u64 = 0x7 << GITS_BASER_TYPE_SHIFT;
const GITS_BASER_TYPE_COLLECTION: u64 = 4;
const GITS_BASER_PHYS_MASK: u64 = 0x0000_ffff_ffff_f000;

fn try_kvm_machine() -> Option<(Kvm, Machine<Arm64>)> {
    let kvm = match Kvm::open() {
        Ok(kvm) => kvm,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM test: /dev/kvm not available on this host");
            return None;
        }
        Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
    };
    let machine = match Arm64::build(&kvm, &TEST_VM_CFG, &[Arm64VcpuConfig]) {
        Ok(machine) => machine,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM test: Arm64::build unsupported on this host");
            return None;
        }
        Err(e) => panic!("unexpected Arm64::build() error: {e:?}"),
    };
    Some((kvm, machine))
}

#[test]
fn kicker_keeps_ram_mapping_alive_until_dropped() {
    let Some((_kvm, machine)) = try_kvm_machine() else {
        return;
    };
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(TEST_RAM_LEN).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    let weak = {
        let mapping = ram.clone_mapping();
        Arc::downgrade(&mapping)
    };

    machine
        .vm
        .set_ram(0, TEST_RAM_GPA, &ram, false)
        .expect("set_ram");
    let kicker = machine.vcpus[0].kicker();

    drop(machine);
    drop(ram);
    assert!(
        weak.upgrade().is_some(),
        "RAM mapping must stay alive while Kicker holds the run page"
    );
    assert_eq!(weak.strong_count(), 1);

    drop(kicker);
    assert!(
        weak.upgrade().is_none(),
        "RAM mapping must be released once Kicker is dropped"
    );
    assert_eq!(weak.strong_count(), 0);

    host.release_region(region.id).expect("release_region");
}

#[test]
fn irqchip_keeps_ram_mapping_alive_until_dropped() {
    let Some((_kvm, machine)) = try_kvm_machine() else {
        return;
    };
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(TEST_RAM_LEN).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    let weak = {
        let mapping = ram.clone_mapping();
        Arc::downgrade(&mapping)
    };

    machine
        .vm
        .set_ram(0, TEST_RAM_GPA, &ram, false)
        .expect("set_ram");
    let Machine {
        vcpus, irqchip, vm, ..
    } = machine;

    drop(vcpus);
    drop(vm);
    drop(ram);
    assert!(
        weak.upgrade().is_some(),
        "RAM mapping must stay alive while Arm64IrqChip holds the vGIC device fd"
    );
    assert_eq!(weak.strong_count(), 1);

    drop(irqchip);
    assert!(
        weak.upgrade().is_none(),
        "RAM mapping must be released once Arm64IrqChip is dropped"
    );
    assert_eq!(weak.strong_count(), 0);

    host.release_region(region.id).expect("release_region");
}

#[test]
fn backup_bitmap_collects_its_save_tables_write() {
    let Some((_kvm, machine)) = try_kvm_machine() else {
        return;
    };

    let mut create_its = KvmCreateDevice {
        dev_type: KVM_DEV_TYPE_ARM_VGIC_ITS,
        fd: 0,
        flags: 0,
    };
    let its_fd = match kvm_ioctl(
        machine.vm.as_raw_fd(),
        KVM_CREATE_DEVICE,
        (&raw mut create_its) as c_long,
    ) {
        Ok(_) => {
            let raw = RawFd::try_from(create_its.fd).expect("valid ITS device fd");
            // SAFETY: `KVM_CREATE_DEVICE` succeeded and returned a fresh owned device fd.
            unsafe { OwnedFd::from_raw_fd(raw) }
        }
        Err(ENODEV) => {
            eprintln!(
                "skipping arm64 ITS backup-bitmap test: KVM_DEV_TYPE_ARM_VGIC_ITS not available"
            );
            return;
        }
        Err(err) => {
            panic!("KVM_CREATE_DEVICE(KVM_DEV_TYPE_ARM_VGIC_ITS) failed with errno {err}");
        }
    };

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let table_offset: u64 = 64 * 1024;
    let ram_len: usize = 2 * 64 * 1024;
    let region = host.alloc_backing(ram_len).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

    let sentinel = [0xa5u8; 16];
    ram.write(table_offset, &sentinel)
        .expect("seed sentinel bytes");
    machine
        .vm
        .set_ram(0, TEST_RAM_GPA, &ram, false)
        .expect("set_ram");

    set_device_attr_u64(
        its_fd.as_raw_fd(),
        KVM_DEV_ARM_VGIC_GRP_ADDR,
        KVM_VGIC_ITS_ADDR_TYPE,
        TEST_ITS_ADDR,
    )
    .expect("set ITS base address");
    set_device_attr_raw(
        its_fd.as_raw_fd(),
        KVM_DEV_ARM_VGIC_GRP_CTRL,
        KVM_DEV_ARM_VGIC_CTRL_INIT,
        0,
    )
    .expect("init ITS");

    let baser_before = get_device_attr_u64(
        its_fd.as_raw_fd(),
        KVM_DEV_ARM_VGIC_GRP_ITS_REGS,
        GITS_BASER_COLL_OFFSET,
    )
    .expect("read GITS_BASER1");
    assert_eq!(
        (baser_before & GITS_BASER_TYPE_MASK) >> GITS_BASER_TYPE_SHIFT,
        GITS_BASER_TYPE_COLLECTION,
        "GITS_BASER1 must be the collection table register"
    );
    assert_eq!(baser_before & GITS_BASER_VALID, 0);

    let table_gpa = TEST_RAM_GPA + table_offset;
    // 64 KiB-aligned GPA below 2^48 sits directly in bits [47:16] with Size = 0 (1 x 64 KiB page).
    let baser_new = (baser_before & !GITS_BASER_PHYS_MASK & !0xff) | GITS_BASER_VALID | table_gpa;
    set_device_attr_u64(
        its_fd.as_raw_fd(),
        KVM_DEV_ARM_VGIC_GRP_ITS_REGS,
        GITS_BASER_COLL_OFFSET,
        baser_new,
    )
    .expect("write GITS_BASER1");
    let baser_after = get_device_attr_u64(
        its_fd.as_raw_fd(),
        KVM_DEV_ARM_VGIC_GRP_ITS_REGS,
        GITS_BASER_COLL_OFFSET,
    )
    .expect("read back GITS_BASER1");
    assert_ne!(baser_after & GITS_BASER_VALID, 0);
    assert_eq!(baser_after & GITS_BASER_PHYS_MASK, table_gpa);

    machine
        .start_dirty_tracking()
        .expect("start_dirty_tracking");

    let mut dirty = Vec::new();
    machine.take_dirty(&mut dirty).expect("initial take_dirty");
    assert!(
        dirty.is_empty(),
        "expected clean state before ITS save, got {dirty:?}"
    );

    set_device_attr_raw(
        its_fd.as_raw_fd(),
        KVM_DEV_ARM_VGIC_GRP_CTRL,
        KVM_DEV_ARM_ITS_SAVE_TABLES,
        0,
    )
    .expect("KVM_DEV_ARM_ITS_SAVE_TABLES");

    let mut after_bytes = [0u8; 16];
    ram.read(table_offset, &mut after_bytes)
        .expect("read collection table entry");
    assert_eq!(
        &after_bytes[..8],
        &[0u8; 8],
        "ITS save must overwrite the first 8-byte CTE with the terminating zero entry"
    );
    assert_eq!(
        &after_bytes[8..],
        &sentinel[8..],
        "bytes past the 8-byte terminating CTE must remain untouched"
    );

    let expected_page = table_offset / dirty_page_bytes();
    machine
        .take_dirty(&mut dirty)
        .expect("take_dirty after ITS save");
    assert_eq!(
        dirty,
        vec![DirtyPage {
            slot: 0,
            page: expected_page,
        }],
        "backup bitmap must report exactly the page written by KVM_DEV_ARM_ITS_SAVE_TABLES"
    );

    dirty.clear();
    machine
        .take_dirty(&mut dirty)
        .expect("second take_dirty after ITS save");
    assert!(
        dirty.is_empty(),
        "second take_dirty must be empty after KVM_GET_DIRTY_LOG cleared the bitmap, got {dirty:?}"
    );

    // Verify a stop/start cycle drops any uncollected bitmap bits rather than carrying them over.
    set_device_attr_raw(
        its_fd.as_raw_fd(),
        KVM_DEV_ARM_VGIC_GRP_CTRL,
        KVM_DEV_ARM_ITS_SAVE_TABLES,
        0,
    )
    .expect("second KVM_DEV_ARM_ITS_SAVE_TABLES");
    machine.stop_dirty_tracking().expect("stop_dirty_tracking");
    machine
        .start_dirty_tracking()
        .expect("restart start_dirty_tracking");
    machine
        .take_dirty(&mut dirty)
        .expect("take_dirty after restart");
    assert!(
        dirty.is_empty(),
        "restart must not report bitmap bits dirtied before stop_dirty_tracking, got {dirty:?}"
    );
    machine
        .stop_dirty_tracking()
        .expect("final stop_dirty_tracking");

    drop(its_fd);
    drop(machine);
    drop(ram);
    host.release_region(region.id).expect("release_region");
}
