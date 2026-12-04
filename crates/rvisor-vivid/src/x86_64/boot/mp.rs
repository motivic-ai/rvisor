//! Intel MP 1.4 table generation for x86-64 direct boot.
//!
//! Linux source references are to v6.1.193.

use crate::error::Error;
use crate::mem::GuestMemory;
use crate::x86_64::layout::{IOAPIC_ADDR, LAPIC_ADDR, MP_TABLE_ADDR};

use super::MAX_VCPUS;

const MPF_SIZE: usize = 16; // sizeof(struct mpf_intel); arch/x86/include/asm/mpspec_def.h:22-33, arch/x86/kernel/mpparse.c:566
const MPF_SIGNATURE: [u8; 4] = *b"_MP_"; // SMP_MAGIC_IDENT; arch/x86/include/asm/mpspec_def.h:15,23
const MPF_LENGTH_PARAGRAPHS: u8 = 1; // arch/x86/kernel/mpparse.c:572
const MP_SPEC_1_4: u8 = 4; // arch/x86/kernel/mpparse.c:157,575
const MPF_CHECKSUM_OFF: usize = 10; // arch/x86/include/asm/mpspec_def.h:27
const MPC_PHYS_ADDR: u32 = (MP_TABLE_ADDR.raw() + MPF_SIZE as u64) as u32;

const MPC_HEADER_SIZE: usize = 44; // sizeof(struct mpc_table); arch/x86/include/asm/mpspec_def.h:37-49
const MPC_SIGNATURE: [u8; 4] = *b"PCMP"; // arch/x86/include/asm/mpspec_def.h:35,38
const MPC_OEM_ID: [u8; 8] = *b"RVISOR  "; // arch/x86/include/asm/mpspec_def.h:42
const MPC_PRODUCT_ID: [u8; 12] = *b"VIVID       "; // arch/x86/include/asm/mpspec_def.h:43
const MPC_CHECKSUM_OFF: usize = 7; // arch/x86/include/asm/mpspec_def.h:41

pub(super) const MP_PROCESSOR: u8 = 0; // arch/x86/include/asm/mpspec_def.h:53
pub(super) const MP_BUS: u8 = 1; // arch/x86/include/asm/mpspec_def.h:54
pub(super) const MP_IOAPIC: u8 = 2; // arch/x86/include/asm/mpspec_def.h:55
pub(super) const MP_INTSRC: u8 = 3; // arch/x86/include/asm/mpspec_def.h:56
pub(super) const MP_LINTSRC: u8 = 4; // arch/x86/include/asm/mpspec_def.h:57

const MPC_CPU_SIZE: usize = 20; // sizeof(struct mpc_cpu); arch/x86/include/asm/mpspec_def.h:68-76
const MPC_BUS_SIZE: usize = 8; // sizeof(struct mpc_bus); arch/x86/include/asm/mpspec_def.h:78-82
const MPC_IOAPIC_SIZE: usize = 8; // sizeof(struct mpc_ioapic); arch/x86/include/asm/mpspec_def.h:106-112
const MPC_INTSRC_SIZE: usize = 8; // sizeof(struct mpc_intsrc); arch/x86/include/asm/mpspec_def.h:114-122
const MPC_LINTSRC_SIZE: usize = 8; // sizeof(struct mpc_lintsrc); arch/x86/include/asm/mpspec_def.h:145-153

pub(super) const CPU_ENABLED: u8 = 1; // arch/x86/include/asm/mpspec_def.h:61
pub(super) const CPU_BOOTPROCESSOR: u8 = 2; // arch/x86/include/asm/mpspec_def.h:62
const LAPIC_VERSION: u8 = 0x14; // arch/x86/kvm/lapic.c:59, arch/x86/include/asm/apicdef.h:33 (APIC_XAPIC)
const CPU_SIGNATURE_FAMILY_6: u32 = 0x0600; // CPU_FAMILY_MASK; arch/x86/include/asm/mpspec_def.h:66,73

const BUSTYPE_ISA: [u8; 6] = *b"ISA   "; // arch/x86/include/asm/mpspec_def.h:86, arch/x86/kernel/mpparse.c:344,473
pub(super) const MPC_APIC_USABLE: u8 = 0x01; // arch/x86/include/asm/mpspec_def.h:104
const IOAPIC_VERSION: u8 = 0x11; // arch/x86/kvm/ioapic.h:14 (IOAPIC_VERSION_ID)

const MP_IRQ_INT: u8 = 0; // mp_INT; arch/x86/include/asm/mpspec_def.h:125
const MP_IRQ_NMI: u8 = 1; // mp_NMI; arch/x86/include/asm/mpspec_def.h:126
const MP_IRQ_EXTINT: u8 = 3; // mp_ExtINT; arch/x86/include/asm/mpspec_def.h:128
const MP_IRQ_DEFAULT_FLAGS: u16 = 0; // MP_IRQPOL_DEFAULT | MP_IRQTRIG_DEFAULT; arch/x86/include/asm/mpspec_def.h:131,137
pub(super) const MP_APIC_ALL: u8 = 0xff; // arch/x86/include/asm/mpspec_def.h:143
const ISA_IRQ_COUNT: u8 = 16;
const LINT_COUNT: usize = 2;

const MPC_FIXED_ENTRIES: u16 = 1 + 1 + ISA_IRQ_COUNT as u16 + LINT_COUNT as u16;
const MPC_FIXED_LEN: usize = MPC_HEADER_SIZE
    + MPC_BUS_SIZE
    + MPC_IOAPIC_SIZE
    + ISA_IRQ_COUNT as usize * MPC_INTSRC_SIZE
    + LINT_COUNT * MPC_LINTSRC_SIZE;
const MAX_MPC_LEN: usize = MPC_FIXED_LEN + MAX_VCPUS as usize * MPC_CPU_SIZE;
pub(super) const MAX_MP_TOTAL_LEN: usize = MPF_SIZE + MAX_MPC_LEN;

const _: () = {
    assert!(MPC_PHYS_ADDR as u64 == MP_TABLE_ADDR.raw() + MPF_SIZE as u64);
    assert!(MAX_MPC_LEN <= u16::MAX as usize);
};

pub(super) fn mp_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

pub(super) const fn mp_table_lengths(vcpus: u8) -> (usize, usize) {
    let mpc_len = MPC_FIXED_LEN + vcpus as usize * MPC_CPU_SIZE;
    (mpc_len, MPF_SIZE + mpc_len)
}

pub(super) fn write_mp_table(mem: &GuestMemory, vcpus: u8) -> Result<(), Error> {
    let (mpc_len, total_len) = mp_table_lengths(vcpus);
    let entry_count = u16::from(vcpus) + MPC_FIXED_ENTRIES;
    let ioapic_id = vcpus;

    let mut table = Vec::with_capacity(total_len);

    // MP Floating Pointer Structure (struct mpf_intel, 16 bytes).
    table.extend_from_slice(&MPF_SIGNATURE);
    table.extend_from_slice(&MPC_PHYS_ADDR.to_le_bytes());
    table.push(MPF_LENGTH_PARAGRAPHS);
    table.push(MP_SPEC_1_4);
    table.push(0); // checksum
    table.extend_from_slice(&[0u8; 5]); // feature1..feature5
    let mpf_csum = mp_checksum(&table);
    if let Some(slot) = table.get_mut(MPF_CHECKSUM_OFF) {
        *slot = mpf_csum;
    }

    // MP Configuration Table Header (struct mpc_table, 44 bytes).
    table.extend_from_slice(&MPC_SIGNATURE);
    table.extend_from_slice(&(mpc_len as u16).to_le_bytes());
    table.push(MP_SPEC_1_4);
    table.push(0); // checksum
    table.extend_from_slice(&MPC_OEM_ID);
    table.extend_from_slice(&MPC_PRODUCT_ID);
    table.extend_from_slice(&[0u8; 6]); // oemptr (4) + oemsize (2)
    table.extend_from_slice(&entry_count.to_le_bytes());
    table.extend_from_slice(&LAPIC_ADDR.to_le_bytes());
    table.extend_from_slice(&[0u8; 4]); // ext_len (2) + ext_checksum (1) + reserved (1)

    // Processor entries: APIC IDs 0..vcpus, CPU 0 marked as boot processor.
    for cpu_id in 0..vcpus {
        let flags = if cpu_id == 0 {
            CPU_ENABLED | CPU_BOOTPROCESSOR
        } else {
            CPU_ENABLED
        };
        table.push(MP_PROCESSOR);
        table.push(cpu_id);
        table.push(LAPIC_VERSION);
        table.push(flags);
        table.extend_from_slice(&CPU_SIGNATURE_FAMILY_6.to_le_bytes());
        table.extend_from_slice(&[0u8; 12]); // featureflag (4) + reserved (8)
    }

    // ISA bus entry (bus id 0).
    table.push(MP_BUS);
    table.push(0);
    table.extend_from_slice(&BUSTYPE_ISA);

    // I/O APIC entry: APIC ID = vcpus (strictly above processor IDs 0..=vcpus-1).
    table.push(MP_IOAPIC);
    table.push(ioapic_id);
    table.push(IOAPIC_VERSION);
    table.push(MPC_APIC_USABLE);
    table.extend_from_slice(&IOAPIC_ADDR.to_le_bytes());

    // I/O interrupt source entries: ISA IRQs 0..=15 routed 1:1 to I/O APIC pins 0..=15.
    for irq in 0..ISA_IRQ_COUNT {
        table.push(MP_INTSRC);
        table.push(MP_IRQ_INT);
        table.extend_from_slice(&MP_IRQ_DEFAULT_FLAGS.to_le_bytes());
        table.push(0);
        table.push(irq);
        table.push(ioapic_id);
        table.push(irq);
    }

    // Local interrupt entries: ExtINT -> LINT0, NMI -> LINT1 on all local APICs.
    for (pin, irq_type) in [(0u8, MP_IRQ_EXTINT), (1u8, MP_IRQ_NMI)] {
        table.push(MP_LINTSRC);
        table.push(irq_type);
        table.extend_from_slice(&MP_IRQ_DEFAULT_FLAGS.to_le_bytes());
        table.push(0);
        table.push(0);
        table.push(MP_APIC_ALL);
        table.push(pin);
    }

    if let Some(mpc) = table.get(MPF_SIZE..) {
        let mpc_csum = mp_checksum(mpc);
        if let Some(slot) = table.get_mut(MPF_SIZE + MPC_CHECKSUM_OFF) {
            *slot = mpc_csum;
        }
    }

    mem.write(MP_TABLE_ADDR, &table)
}
