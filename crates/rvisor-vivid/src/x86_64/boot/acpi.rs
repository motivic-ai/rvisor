//! Minimal ACPI 6.3 table generation (RSDP, XSDT, FADT, DSDT, MADT) for x86-64 direct boot.
//!
//! Linux source references are to v6.1.193.

use crate::error::Error;
use crate::mem::GuestMemory;
use crate::x86_64::layout::{
    ACPI_DSDT_ADDR, ACPI_FADT_ADDR, ACPI_MADT_ADDR, ACPI_PM1_CNT_LEN, ACPI_PM1_EVT_LEN,
    ACPI_PM1A_CNT_PORT, ACPI_PM1A_EVT_PORT, ACPI_RSDP_ADDR, ACPI_SCI_IRQ, ACPI_SLP_TYP_S5,
    ACPI_XSDT_ADDR, IOAPIC_ADDR, KBD_CMD_PORT, KBD_CMD_RESET, LAPIC_ADDR, LOW_MEM_RESERVED_END,
};

use super::MAX_VCPUS;
use super::mp::mp_checksum;

const ACPI_OEM_ID: [u8; 6] = *b"RVISOR";
const ACPI_OEM_TABLE_ID: [u8; 8] = *b"VIVID   ";
const ACPI_OEM_REVISION: u32 = 1;
const ACPI_CREATOR_ID: [u8; 4] = *b"RVSR";
const ACPI_CREATOR_REVISION: u32 = 1;

pub(super) const ACPI_SDT_HEADER_LEN: usize = 36;
const ACPI_SDT_CHECKSUM_OFF: usize = 9;

pub(super) const ACPI_RSDP_LEN: usize = 36;
const ACPI_RSDP_V1_LEN: usize = 20;
const ACPI_RSDP_SIGNATURE: [u8; 8] = *b"RSD PTR ";

pub(super) const ACPI_XSDT_LEN: usize = ACPI_SDT_HEADER_LEN + 2 * 8;
pub(super) const ACPI_FADT_LEN: usize = 276;
// NO_VGA | NO_MSI | NO_ASPM | NO_CMOS_RTC (include/acpi/actbl.h:260-265).
pub(super) const ACPI_FADT_BOOT_FLAGS: u16 = (1 << 2) | (1 << 3) | (1 << 4) | (1 << 5);
// PWR_BUTTON | SLP_BUTTON | RESET_REG_SUP (include/acpi/actbl.h:280-286).
// Intentionally omits HW_REDUCED_ACPI so Linux keeps IOAPIC_DOMAIN_LEGACY and
// `virtio_mmio.device=...:<irq>` command-line IRQs work for both ACPI and non-ACPI guests.
const ACPI_FADT_FLAGS: u32 = (1 << 4) | (1 << 5) | (1 << 10);
const ACPI_FADT_MINOR_VERSION: u8 = 3; // ACPI 6.3

// Name (\_S5, Package (4) { 0x05, 0x05, 0x00, 0x00 })
const ACPI_DSDT_S5_AML: [u8; 14] = [
    0x08,
    b'_',
    b'S',
    b'5',
    b'_',
    0x12,
    0x08,
    0x04,
    0x0a,
    ACPI_SLP_TYP_S5,
    0x0a,
    ACPI_SLP_TYP_S5,
    0x00,
    0x00,
];
pub(super) const ACPI_DSDT_LEN: usize = ACPI_SDT_HEADER_LEN + ACPI_DSDT_S5_AML.len();

const ACPI_MADT_FIXED_LEN: usize = ACPI_SDT_HEADER_LEN + 8;
const ACPI_MADT_LAPIC_LEN: usize = 8;
const ACPI_MADT_IOAPIC_LEN: usize = 12;
pub(super) const ACPI_MADT_FLAG_PCAT_COMPAT: u32 = 1; // in-kernel dual-8259 PIC present
const MAX_MADT_LEN: usize = acpi_madt_len(MAX_VCPUS);

pub(super) const fn acpi_madt_len(vcpus: u8) -> usize {
    ACPI_MADT_FIXED_LEN + vcpus as usize * ACPI_MADT_LAPIC_LEN + ACPI_MADT_IOAPIC_LEN
}

const _: () = {
    assert!(ACPI_RSDP_ADDR.raw() + ACPI_RSDP_LEN as u64 <= ACPI_XSDT_ADDR.raw());
    assert!(ACPI_XSDT_ADDR.raw() + ACPI_XSDT_LEN as u64 <= ACPI_FADT_ADDR.raw());
    assert!(ACPI_FADT_ADDR.raw() + ACPI_FADT_LEN as u64 <= ACPI_DSDT_ADDR.raw());
    assert!(ACPI_DSDT_ADDR.raw() + ACPI_DSDT_LEN as u64 <= ACPI_MADT_ADDR.raw());
    assert!(ACPI_MADT_ADDR.raw() + MAX_MADT_LEN as u64 <= LOW_MEM_RESERVED_END);
    assert!(ACPI_DSDT_ADDR.raw() <= u32::MAX as u64);
};

fn write_sdt_header(sig: &[u8; 4], len: usize, revision: u8) -> [u8; ACPI_SDT_HEADER_LEN] {
    let mut hdr = [0u8; ACPI_SDT_HEADER_LEN];
    hdr[0..4].copy_from_slice(sig);
    hdr[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    hdr[8] = revision;
    hdr[10..16].copy_from_slice(&ACPI_OEM_ID);
    hdr[16..24].copy_from_slice(&ACPI_OEM_TABLE_ID);
    hdr[24..28].copy_from_slice(&ACPI_OEM_REVISION.to_le_bytes());
    hdr[28..32].copy_from_slice(&ACPI_CREATOR_ID);
    hdr[32..36].copy_from_slice(&ACPI_CREATOR_REVISION.to_le_bytes());
    hdr
}

fn finalize_sdt_checksum(table: &mut [u8]) {
    if let Some(slot) = table.get_mut(ACPI_SDT_CHECKSUM_OFF) {
        *slot = 0;
    }
    let csum = mp_checksum(table);
    if let Some(slot) = table.get_mut(ACPI_SDT_CHECKSUM_OFF) {
        *slot = csum;
    }
}

fn gas_io(port: u16, bit_width: u8, access_size: u8) -> [u8; 12] {
    let mut gas = [0u8; 12];
    gas[0] = 1; // SystemIO
    gas[1] = bit_width;
    gas[2] = 0; // BitOffset
    gas[3] = access_size;
    gas[4..12].copy_from_slice(&u64::from(port).to_le_bytes());
    gas
}

pub(super) fn write_acpi_tables(mem: &GuestMemory, vcpus: u8) -> Result<(), Error> {
    // RSDP (ACPI 2.0+, 36 bytes at ACPI_RSDP_ADDR).
    let mut rsdp = [0u8; ACPI_RSDP_LEN];
    rsdp[0..8].copy_from_slice(&ACPI_RSDP_SIGNATURE);
    rsdp[9..15].copy_from_slice(&ACPI_OEM_ID);
    rsdp[15] = 2; // Revision 2 (ACPI 2.0+)
    rsdp[20..24].copy_from_slice(&(ACPI_RSDP_LEN as u32).to_le_bytes());
    rsdp[24..32].copy_from_slice(&ACPI_XSDT_ADDR.raw().to_le_bytes());
    rsdp[8] = mp_checksum(&rsdp[..ACPI_RSDP_V1_LEN]);
    rsdp[32] = mp_checksum(&rsdp);
    mem.write(ACPI_RSDP_ADDR, &rsdp)?;

    // XSDT (52 bytes at ACPI_XSDT_ADDR): points to FADT and MADT.
    let mut xsdt = [0u8; ACPI_XSDT_LEN];
    xsdt[..ACPI_SDT_HEADER_LEN].copy_from_slice(&write_sdt_header(b"XSDT", ACPI_XSDT_LEN, 1));
    xsdt[36..44].copy_from_slice(&ACPI_FADT_ADDR.raw().to_le_bytes());
    xsdt[44..52].copy_from_slice(&ACPI_MADT_ADDR.raw().to_le_bytes());
    finalize_sdt_checksum(&mut xsdt);
    mem.write(ACPI_XSDT_ADDR, &xsdt)?;

    // FADT (276 bytes at ACPI_FADT_ADDR): minimal ACPI 6.3 FADT with PM1a_EVT_BLK, PM1a_CNT_BLK,
    // SMI_CMD = 0 (always in ACPI mode), SCI_INT = 12, and RESET_REG = 0x64/0xfe.
    let mut fadt = [0u8; ACPI_FADT_LEN];
    fadt[..ACPI_SDT_HEADER_LEN].copy_from_slice(&write_sdt_header(b"FACP", ACPI_FADT_LEN, 6));
    fadt[40..44].copy_from_slice(&(ACPI_DSDT_ADDR.raw() as u32).to_le_bytes());
    fadt[46..48].copy_from_slice(&ACPI_SCI_IRQ.to_le_bytes());
    fadt[56..60].copy_from_slice(&u32::from(ACPI_PM1A_EVT_PORT).to_le_bytes());
    fadt[64..68].copy_from_slice(&u32::from(ACPI_PM1A_CNT_PORT).to_le_bytes());
    fadt[88] = ACPI_PM1_EVT_LEN;
    fadt[89] = ACPI_PM1_CNT_LEN;
    fadt[109..111].copy_from_slice(&ACPI_FADT_BOOT_FLAGS.to_le_bytes());
    fadt[112..116].copy_from_slice(&ACPI_FADT_FLAGS.to_le_bytes());
    fadt[116..128].copy_from_slice(&gas_io(KBD_CMD_PORT, 8, 1));
    fadt[128] = KBD_CMD_RESET;
    fadt[131] = ACPI_FADT_MINOR_VERSION;
    fadt[140..148].copy_from_slice(&ACPI_DSDT_ADDR.raw().to_le_bytes());
    fadt[148..160].copy_from_slice(&gas_io(ACPI_PM1A_EVT_PORT, 32, 2));
    fadt[172..184].copy_from_slice(&gas_io(ACPI_PM1A_CNT_PORT, 16, 2));
    finalize_sdt_checksum(&mut fadt);
    mem.write(ACPI_FADT_ADDR, &fadt)?;

    // DSDT (50 bytes at ACPI_DSDT_ADDR): \_S5 package for S5 power-off.
    let mut dsdt = [0u8; ACPI_DSDT_LEN];
    dsdt[..ACPI_SDT_HEADER_LEN].copy_from_slice(&write_sdt_header(b"DSDT", ACPI_DSDT_LEN, 2));
    dsdt[ACPI_SDT_HEADER_LEN..].copy_from_slice(&ACPI_DSDT_S5_AML);
    finalize_sdt_checksum(&mut dsdt);
    mem.write(ACPI_DSDT_ADDR, &dsdt)?;

    // MADT (36 + 8 + 8*vcpus + 12 bytes at ACPI_MADT_ADDR): Local APICs + I/O APIC.
    let madt_total_len = acpi_madt_len(vcpus);
    let mut madt = Vec::with_capacity(madt_total_len);
    madt.extend_from_slice(&write_sdt_header(b"APIC", madt_total_len, 3));
    madt.extend_from_slice(&LAPIC_ADDR.to_le_bytes());
    madt.extend_from_slice(&ACPI_MADT_FLAG_PCAT_COMPAT.to_le_bytes());
    for cpu_id in 0..vcpus {
        madt.extend_from_slice(&[0, 8, cpu_id, cpu_id, 1, 0, 0, 0]);
    }
    madt.extend_from_slice(&[1, 12, vcpus, 0]);
    madt.extend_from_slice(&IOAPIC_ADDR.to_le_bytes());
    madt.extend_from_slice(&0u32.to_le_bytes()); // Global System Interrupt Base = 0
    finalize_sdt_checksum(&mut madt);
    mem.write(ACPI_MADT_ADDR, &madt)
}
