//! x86-64 Linux 64-bit direct-boot tables and command-line helpers.
//!
//! Linux source references are to v6.1.193.

use core::fmt::Write as _;

use crate::error::Error;
use crate::loader::LoadedKernel;
use crate::mem::{GuestAddress, GuestMemory};
use crate::x86_64::layout::{
    ACPI_DSDT_ADDR, ACPI_FADT_ADDR, ACPI_MADT_ADDR, ACPI_PM1_CNT_LEN, ACPI_PM1_EVT_LEN,
    ACPI_PM1A_CNT_PORT, ACPI_PM1A_EVT_PORT, ACPI_RSDP_ADDR, ACPI_SCI_IRQ, ACPI_SLP_TYP_S5,
    ACPI_XSDT_ADDR, BOOT_PARAMS_ADDR, BOOT_PARAMS_SIZE, CMDLINE_ADDR, CMDLINE_MAX_SIZE, GDT_ADDR,
    INITIAL_STACK_TOP, IOAPIC_ADDR, KBD_CMD_PORT, KBD_CMD_RESET, LAPIC_ADDR, LOW_MEM_RESERVED_END,
    MIN_RAM_BYTES, MP_TABLE_ADDR, PAGE_TABLE_SIZE, PD_ADDR, PDPT_ADDR, PML4_ADDR, initrd_address,
    ram_regions,
};

const GDT_ENTRIES: usize = 4; // null, null, __BOOT_CS (0x10), __BOOT_DS (0x18); arch/x86/include/asm/segment.h:22-26
const GDT_SIZE: u64 = (GDT_ENTRIES * 8) as u64;
const GDT_LIMIT: u16 = (GDT_ENTRIES * 8 - 1) as u16; // arch/x86/kernel/head_64.S:659 (GDT_ENTRIES*8-1)
const GDT_BOOT_CS_DESC: u64 = 0x00af_9b00_0000_ffff; // GDT_ENTRY_INIT(0xa09b, 0, 0xfffff); arch/x86/kernel/cpu/common.c:219
const GDT_BOOT_DS_DESC: u64 = 0x00cf_9300_0000_ffff; // GDT_ENTRY_INIT(0xc093, 0, 0xfffff); arch/x86/kernel/cpu/common.c:220

const PAGE_TABLE_LEN: usize = PAGE_TABLE_SIZE as usize;
const PAGE_PRESENT: u64 = 1 << 0; // arch/x86/include/asm/pgtable_types.h:10,41 (_PAGE_PRESENT)
const PAGE_RW: u64 = 1 << 1; // arch/x86/include/asm/pgtable_types.h:11,42 (_PAGE_RW)
const PAGE_PSE: u64 = 1 << 7; // arch/x86/include/asm/pgtable_types.h:17,48 (_PAGE_PSE)
const PD_ENTRIES: usize = 512; // 512 * 2 MiB = 1 GiB identity mapping
const TWO_MIB: u64 = 2 * 1024 * 1024;
const IDENTITY_MAP_LIMIT: u64 = PD_ENTRIES as u64 * TWO_MIB; // 1 GiB

const INITIAL_STACK_BOTTOM: u64 = BOOT_PARAMS_ADDR.raw() + BOOT_PARAMS_SIZE; // 0x8000
const INITIAL_STACK_END: u64 = PML4_ADDR.raw(); // 0x9000
const INITIAL_STACK_SIZE: u64 = INITIAL_STACK_END - INITIAL_STACK_BOTTOM;

const BOOT_PARAMS_LEN: usize = BOOT_PARAMS_SIZE as usize;
const CMDLINE_PTR: u32 = CMDLINE_ADDR.raw() as u32;
const LOW_RESERVED_SIZE: u64 = LOW_MEM_RESERVED_END - MP_TABLE_ADDR.raw();

const BP_ACPI_RSDP_ADDR_OFF: usize = 0x070; // Documentation/x86/zero-page.rst, arch/x86/include/uapi/asm/bootparam.h (boot protocol >= 2.14)
const BP_E820_ENTRIES_OFF: usize = 0x1e8; // Documentation/x86/zero-page.rst:36, arch/x86/include/uapi/asm/bootparam.h:206
const BP_HDR_BOOT_FLAG_OFF: usize = 0x1fe; // Documentation/x86/boot.rst:195, arch/x86/include/uapi/asm/bootparam.h:74,225
const BP_HDR_HEADER_OFF: usize = 0x202; // Documentation/x86/boot.rst:197, arch/x86/include/uapi/asm/bootparam.h:76,225
const BP_HDR_VERSION_OFF: usize = 0x206; // Documentation/x86/boot.rst:198, arch/x86/include/uapi/asm/bootparam.h:77,225
const BP_HDR_TYPE_OF_LOADER_OFF: usize = 0x210; // Documentation/x86/boot.rst:202, arch/x86/include/uapi/asm/bootparam.h:81,225
const BP_HDR_LOADFLAGS_OFF: usize = 0x211; // Documentation/x86/boot.rst:203, arch/x86/include/uapi/asm/bootparam.h:82,225
const BP_HDR_RAMDISK_IMAGE_OFF: usize = 0x218; // Documentation/x86/boot.rst:206
const BP_HDR_RAMDISK_SIZE_OFF: usize = 0x21c; // Documentation/x86/boot.rst:207
const BP_HDR_CMD_LINE_PTR_OFF: usize = 0x228; // Documentation/x86/boot.rst:212, arch/x86/include/uapi/asm/bootparam.h:91,225
const BP_E820_TABLE_OFF: usize = 0x2d0; // Documentation/x86/zero-page.rst:44, arch/x86/include/uapi/asm/e820.h:4

const BOOT_FLAG_MAGIC: u16 = 0xaa55; // Documentation/x86/boot.rst:195,338, arch/x86/boot/header.S:231
const BOOT_HEADER_SIGNATURE: u32 = 0x5372_6448; // "HdrS"; Documentation/x86/boot.rst:241,359, arch/x86/boot/header.S:246
const BOOT_PROTOCOL_VERSION: u16 = 0x020f; // protocol 2.15; arch/x86/boot/header.S:247, Documentation/x86/boot.rst:368
const TYPE_OF_LOADER_UNDEFINED: u8 = 0xff; // Documentation/x86/boot.rst:421,453
const LOADFLAGS_LOADED_HIGH: u8 = 1 << 0; // arch/x86/include/uapi/asm/bootparam.h:27, Documentation/x86/boot.rst:471-474

const E820_ENTRY_SIZE: usize = 20; // sizeof(struct boot_e820_entry); arch/x86/include/uapi/asm/bootparam.h:142-146
const E820_RAM: u32 = 1; // arch/x86/include/uapi/asm/e820.h:31 (E820_RAM)
const E820_RESERVED: u32 = 2; // arch/x86/include/uapi/asm/e820.h:32 (E820_RESERVED)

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

const MP_PROCESSOR: u8 = 0; // arch/x86/include/asm/mpspec_def.h:53
const MP_BUS: u8 = 1; // arch/x86/include/asm/mpspec_def.h:54
const MP_IOAPIC: u8 = 2; // arch/x86/include/asm/mpspec_def.h:55
const MP_INTSRC: u8 = 3; // arch/x86/include/asm/mpspec_def.h:56
const MP_LINTSRC: u8 = 4; // arch/x86/include/asm/mpspec_def.h:57

const MPC_CPU_SIZE: usize = 20; // sizeof(struct mpc_cpu); arch/x86/include/asm/mpspec_def.h:68-76
const MPC_BUS_SIZE: usize = 8; // sizeof(struct mpc_bus); arch/x86/include/asm/mpspec_def.h:78-82
const MPC_IOAPIC_SIZE: usize = 8; // sizeof(struct mpc_ioapic); arch/x86/include/asm/mpspec_def.h:106-112
const MPC_INTSRC_SIZE: usize = 8; // sizeof(struct mpc_intsrc); arch/x86/include/asm/mpspec_def.h:114-122
const MPC_LINTSRC_SIZE: usize = 8; // sizeof(struct mpc_lintsrc); arch/x86/include/asm/mpspec_def.h:145-153

const CPU_ENABLED: u8 = 1; // arch/x86/include/asm/mpspec_def.h:61
const CPU_BOOTPROCESSOR: u8 = 2; // arch/x86/include/asm/mpspec_def.h:62
const LAPIC_VERSION: u8 = 0x14; // arch/x86/kvm/lapic.c:59, arch/x86/include/asm/apicdef.h:33 (APIC_XAPIC)
const CPU_SIGNATURE_FAMILY_6: u32 = 0x0600; // CPU_FAMILY_MASK; arch/x86/include/asm/mpspec_def.h:66,73

const BUSTYPE_ISA: [u8; 6] = *b"ISA   "; // arch/x86/include/asm/mpspec_def.h:86, arch/x86/kernel/mpparse.c:344,473
const MPC_APIC_USABLE: u8 = 0x01; // arch/x86/include/asm/mpspec_def.h:104
const IOAPIC_VERSION: u8 = 0x11; // arch/x86/kvm/ioapic.h:14 (IOAPIC_VERSION_ID)

const MP_IRQ_INT: u8 = 0; // mp_INT; arch/x86/include/asm/mpspec_def.h:125
const MP_IRQ_NMI: u8 = 1; // mp_NMI; arch/x86/include/asm/mpspec_def.h:126
const MP_IRQ_EXTINT: u8 = 3; // mp_ExtINT; arch/x86/include/asm/mpspec_def.h:128
const MP_IRQ_DEFAULT_FLAGS: u16 = 0; // MP_IRQPOL_DEFAULT | MP_IRQTRIG_DEFAULT; arch/x86/include/asm/mpspec_def.h:131,137
const MP_APIC_ALL: u8 = 0xff; // arch/x86/include/asm/mpspec_def.h:143
const ISA_IRQ_COUNT: u8 = 16;
const LINT_COUNT: usize = 2;

const MPC_FIXED_ENTRIES: u16 = 1 + 1 + ISA_IRQ_COUNT as u16 + LINT_COUNT as u16;
const MPC_FIXED_LEN: usize = MPC_HEADER_SIZE
    + MPC_BUS_SIZE
    + MPC_IOAPIC_SIZE
    + ISA_IRQ_COUNT as usize * MPC_INTSRC_SIZE
    + LINT_COUNT * MPC_LINTSRC_SIZE;
const MAX_MPC_LEN: usize = MPC_FIXED_LEN + MAX_VCPUS as usize * MPC_CPU_SIZE;
const MAX_MP_TOTAL_LEN: usize = MPF_SIZE + MAX_MPC_LEN;

const ACPI_OEM_ID: [u8; 6] = *b"RVISOR";
const ACPI_OEM_TABLE_ID: [u8; 8] = *b"VIVID   ";
const ACPI_OEM_REVISION: u32 = 1;
const ACPI_CREATOR_ID: [u8; 4] = *b"RVSR";
const ACPI_CREATOR_REVISION: u32 = 1;

const ACPI_SDT_HEADER_LEN: usize = 36;
const ACPI_SDT_CHECKSUM_OFF: usize = 9;

const ACPI_RSDP_LEN: usize = 36;
const ACPI_RSDP_V1_LEN: usize = 20;
const ACPI_RSDP_SIGNATURE: [u8; 8] = *b"RSD PTR ";

const ACPI_XSDT_LEN: usize = ACPI_SDT_HEADER_LEN + 2 * 8;
const ACPI_FADT_LEN: usize = 276;
// NO_VGA | NO_MSI | NO_ASPM | NO_CMOS_RTC (include/acpi/actbl.h:260-265).
const ACPI_FADT_BOOT_FLAGS: u16 = (1 << 2) | (1 << 3) | (1 << 4) | (1 << 5);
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
const ACPI_DSDT_LEN: usize = ACPI_SDT_HEADER_LEN + ACPI_DSDT_S5_AML.len();

const ACPI_MADT_FIXED_LEN: usize = ACPI_SDT_HEADER_LEN + 8;
const ACPI_MADT_LAPIC_LEN: usize = 8;
const ACPI_MADT_IOAPIC_LEN: usize = 12;
const ACPI_MADT_FLAG_PCAT_COMPAT: u32 = 1; // in-kernel dual-8259 PIC present
const MAX_MADT_LEN: usize = acpi_madt_len(MAX_VCPUS);

const fn acpi_madt_len(vcpus: u8) -> usize {
    ACPI_MADT_FIXED_LEN + vcpus as usize * ACPI_MADT_LAPIC_LEN + ACPI_MADT_IOAPIC_LEN
}

const _: () = {
    assert!(PAGE_TABLE_LEN as u64 == PAGE_TABLE_SIZE);
    assert!(BOOT_PARAMS_LEN as u64 == BOOT_PARAMS_SIZE);
    assert!(CMDLINE_PTR as u64 == CMDLINE_ADDR.raw());
    assert!(MPC_PHYS_ADDR as u64 == MP_TABLE_ADDR.raw() + MPF_SIZE as u64);
    assert!(MAX_MPC_LEN <= u16::MAX as usize);
    assert!(MP_TABLE_ADDR.raw() + MAX_MP_TOTAL_LEN as u64 <= ACPI_RSDP_ADDR.raw());
    assert!(ACPI_RSDP_ADDR.raw() + ACPI_RSDP_LEN as u64 <= ACPI_XSDT_ADDR.raw());
    assert!(ACPI_XSDT_ADDR.raw() + ACPI_XSDT_LEN as u64 <= ACPI_FADT_ADDR.raw());
    assert!(ACPI_FADT_ADDR.raw() + ACPI_FADT_LEN as u64 <= ACPI_DSDT_ADDR.raw());
    assert!(ACPI_DSDT_ADDR.raw() + ACPI_DSDT_LEN as u64 <= ACPI_MADT_ADDR.raw());
    assert!(ACPI_MADT_ADDR.raw() + MAX_MADT_LEN as u64 <= LOW_MEM_RESERVED_END);
    assert!(ACPI_DSDT_ADDR.raw() <= u32::MAX as u64);
    assert!(MIN_RAM_BYTES >= LOW_MEM_RESERVED_END);
    assert!(BP_E820_TABLE_OFF + 4 * E820_ENTRY_SIZE <= BOOT_PARAMS_LEN);
};

/// Largest vCPU count: local APIC ids `0..vcpus` and the I/O APIC id `vcpus` stay below the
/// xAPIC broadcast id 255.
pub const MAX_VCPUS: u8 = 254;

/// Configuration for writing x86-64 64-bit direct-boot tables into guest RAM.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BootConfig<'a> {
    /// Total configured guest RAM in bytes.
    pub ram_bytes: u64,
    /// Number of vCPUs (`1..=MAX_VCPUS`).
    pub vcpus: u8,
    /// ASCII kernel command line without interior NUL bytes.
    pub cmdline: &'a str,
    /// Optional initial RAM disk.
    pub initrd: Option<&'a [u8]>,
    /// Physical bounds and entry point of the loaded kernel image.
    pub kernel: LoadedKernel,
}

/// The register state the boot vCPU starts with.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BootEntry {
    /// Initial instruction pointer (`rip`).
    pub rip: u64,
    /// Initial `rsi` register pointing to `struct boot_params`.
    pub rsi: u64,
    /// Initial stack pointer top (`rsp`).
    pub rsp: u64,
    /// Physical address of the PML4 root page table (`cr3`).
    pub cr3: u64,
    /// Guest physical base address of the Global Descriptor Table.
    pub gdt_base: u64,
    /// Limit (byte length minus 1) of the Global Descriptor Table.
    pub gdt_limit: u16,
}

fn mp_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

const fn mp_table_lengths(vcpus: u8) -> (usize, usize) {
    let mpc_len = MPC_FIXED_LEN + vcpus as usize * MPC_CPU_SIZE;
    (mpc_len, MPF_SIZE + mpc_len)
}

fn ranges_overlap(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

fn write_gdt(mem: &GuestMemory) -> Result<(), Error> {
    let mut gdt = Vec::with_capacity(GDT_SIZE as usize);
    for desc in [0u64, 0u64, GDT_BOOT_CS_DESC, GDT_BOOT_DS_DESC] {
        gdt.extend_from_slice(&desc.to_le_bytes());
    }
    mem.write(GDT_ADDR, &gdt)
}

fn write_page_tables(mem: &GuestMemory) -> Result<(), Error> {
    let mut pml4 = [0u8; PAGE_TABLE_LEN];
    pml4[0..8].copy_from_slice(&(PDPT_ADDR.raw() | PAGE_PRESENT | PAGE_RW).to_le_bytes());
    mem.write(PML4_ADDR, &pml4)?;

    let mut pdpt = [0u8; PAGE_TABLE_LEN];
    pdpt[0..8].copy_from_slice(&(PD_ADDR.raw() | PAGE_PRESENT | PAGE_RW).to_le_bytes());
    mem.write(PDPT_ADDR, &pdpt)?;

    let mut pd = Vec::with_capacity(PAGE_TABLE_LEN);
    for i in 0..PD_ENTRIES {
        let entry = (i as u64 * TWO_MIB) | PAGE_PRESENT | PAGE_RW | PAGE_PSE;
        pd.extend_from_slice(&entry.to_le_bytes());
    }
    mem.write(PD_ADDR, &pd)
}

fn write_cmdline(mem: &GuestMemory, cmdline: &str) -> Result<(), Error> {
    let mut buf = [0u8; CMDLINE_MAX_SIZE];
    if let Some(dst) = buf.get_mut(..cmdline.len()) {
        dst.copy_from_slice(cmdline.as_bytes());
    }
    mem.write(CMDLINE_ADDR, &buf)
}

fn write_boot_params(
    mem: &GuestMemory,
    regions: &[(GuestAddress, u64)],
    ramdisk_image: u32,
    ramdisk_size: u32,
) -> Result<(), Error> {
    let mut bp = [0u8; BOOT_PARAMS_LEN];

    bp[BP_ACPI_RSDP_ADDR_OFF..BP_ACPI_RSDP_ADDR_OFF + 8]
        .copy_from_slice(&ACPI_RSDP_ADDR.raw().to_le_bytes());

    bp[BP_HDR_BOOT_FLAG_OFF..BP_HDR_BOOT_FLAG_OFF + 2]
        .copy_from_slice(&BOOT_FLAG_MAGIC.to_le_bytes());
    bp[BP_HDR_HEADER_OFF..BP_HDR_HEADER_OFF + 4]
        .copy_from_slice(&BOOT_HEADER_SIGNATURE.to_le_bytes());
    bp[BP_HDR_VERSION_OFF..BP_HDR_VERSION_OFF + 2]
        .copy_from_slice(&BOOT_PROTOCOL_VERSION.to_le_bytes());
    bp[BP_HDR_TYPE_OF_LOADER_OFF] = TYPE_OF_LOADER_UNDEFINED;
    bp[BP_HDR_LOADFLAGS_OFF] = LOADFLAGS_LOADED_HIGH;
    bp[BP_HDR_RAMDISK_IMAGE_OFF..BP_HDR_RAMDISK_IMAGE_OFF + 4]
        .copy_from_slice(&ramdisk_image.to_le_bytes());
    bp[BP_HDR_RAMDISK_SIZE_OFF..BP_HDR_RAMDISK_SIZE_OFF + 4]
        .copy_from_slice(&ramdisk_size.to_le_bytes());
    bp[BP_HDR_CMD_LINE_PTR_OFF..BP_HDR_CMD_LINE_PTR_OFF + 4]
        .copy_from_slice(&CMDLINE_PTR.to_le_bytes());

    let low_len = regions.first().map_or(0, |&(_, len)| len);
    let low_above_1m = low_len.saturating_sub(LOW_MEM_RESERVED_END);

    let mut entries = [(0u64, 0u64, 0u32); 4];
    entries[0] = (0, MP_TABLE_ADDR.raw(), E820_RAM);
    entries[1] = (MP_TABLE_ADDR.raw(), LOW_RESERVED_SIZE, E820_RESERVED);
    entries[2] = (LOW_MEM_RESERVED_END, low_above_1m, E820_RAM);
    let entry_count = if let Some(&(high_base, high_len)) = regions.get(1) {
        entries[3] = (high_base.raw(), high_len, E820_RAM);
        4usize
    } else {
        3usize
    };

    bp[BP_E820_ENTRIES_OFF] = entry_count as u8;
    for (idx, &(addr, size, ty)) in entries.iter().take(entry_count).enumerate() {
        let base = BP_E820_TABLE_OFF + idx * E820_ENTRY_SIZE;
        if let Some(slot) = bp.get_mut(base..base + E820_ENTRY_SIZE) {
            let mut raw = [0u8; E820_ENTRY_SIZE];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..16].copy_from_slice(&size.to_le_bytes());
            raw[16..20].copy_from_slice(&ty.to_le_bytes());
            slot.copy_from_slice(&raw);
        }
    }

    mem.write(BOOT_PARAMS_ADDR, &bp)
}

fn write_mp_table(mem: &GuestMemory, vcpus: u8) -> Result<(), Error> {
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

fn write_acpi_tables(mem: &GuestMemory, vcpus: u8) -> Result<(), Error> {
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

/// Writes the x86-64 GDT, 1 GiB identity page tables, command line, `boot_params` zero page
/// (including E820 map and ACPI RSDP pointer), Intel MP 1.4 table, and minimal ACPI 6.3
/// tables into `mem`, and returns the boot vCPU entry state.
///
/// All configuration, overlap, identity-map, and guest-memory range checks run before any byte is
/// written.
pub fn write_boot_data(mem: &GuestMemory, cfg: &BootConfig<'_>) -> Result<BootEntry, Error> {
    if cfg.vcpus == 0 || cfg.vcpus > MAX_VCPUS {
        return Err(Error::InvalidVcpuCount);
    }

    let regions = ram_regions(cfg.ram_bytes)?;

    let max_cmdline = CMDLINE_MAX_SIZE - 1;
    if cfg.cmdline.len() > max_cmdline {
        return Err(Error::CmdlineTooLong {
            len: cfg.cmdline.len(),
            max: max_cmdline,
        });
    }
    if !cfg.cmdline.is_ascii() {
        return Err(Error::CmdlineNotAscii);
    }
    if cfg.cmdline.as_bytes().contains(&0) {
        return Err(Error::CmdlineContainsNul);
    }

    let k_start = cfg.kernel.start.raw();
    let k_end = cfg.kernel.end.raw();
    let k_entry = cfg.kernel.entry.raw();
    if k_start >= k_end || k_entry < k_start || k_entry >= k_end {
        return Err(Error::InvalidKernelRange {
            start: k_start,
            end: k_end,
            entry: k_entry,
        });
    }

    let boot_areas: [(&'static str, u64, u64); 6] = [
        ("gdt", GDT_ADDR.raw(), GDT_ADDR.raw() + GDT_SIZE),
        (
            "boot_params",
            BOOT_PARAMS_ADDR.raw(),
            BOOT_PARAMS_ADDR.raw() + BOOT_PARAMS_SIZE,
        ),
        ("initial_stack", INITIAL_STACK_BOTTOM, INITIAL_STACK_END),
        (
            "page_tables",
            PML4_ADDR.raw(),
            PD_ADDR.raw() + PAGE_TABLE_SIZE,
        ),
        (
            "cmdline",
            CMDLINE_ADDR.raw(),
            CMDLINE_ADDR.raw() + CMDLINE_MAX_SIZE as u64,
        ),
        ("mp_table", MP_TABLE_ADDR.raw(), LOW_MEM_RESERVED_END),
    ];
    for (area, start, end) in boot_areas {
        if ranges_overlap(k_start, k_end, start, end) {
            return Err(Error::KernelOverlapsBootData {
                kernel_start: k_start,
                kernel_end: k_end,
                area,
            });
        }
    }

    let kernel_in_ram = regions.iter().any(|&(base, len)| {
        base.raw()
            .checked_add(len)
            .is_some_and(|reg_end| k_start >= base.raw() && k_end <= reg_end)
    });
    if !kernel_in_ram {
        return Err(Error::KernelOutsideRam {
            kernel_start: k_start,
            kernel_end: k_end,
        });
    }

    if k_end > IDENTITY_MAP_LIMIT {
        return Err(Error::KernelAboveIdentityMap {
            end: k_end,
            limit: IDENTITY_MAP_LIMIT,
        });
    }

    let (_, mp_total_len) = mp_table_lengths(cfg.vcpus);
    let madt_total_len = acpi_madt_len(cfg.vcpus);

    mem.check_range(GDT_ADDR, GDT_SIZE)?;
    mem.check_range(BOOT_PARAMS_ADDR, BOOT_PARAMS_SIZE)?;
    mem.check_range(GuestAddress(INITIAL_STACK_BOTTOM), INITIAL_STACK_SIZE)?;
    mem.check_range(PML4_ADDR, PAGE_TABLE_SIZE)?;
    mem.check_range(PDPT_ADDR, PAGE_TABLE_SIZE)?;
    mem.check_range(PD_ADDR, PAGE_TABLE_SIZE)?;
    mem.check_range(CMDLINE_ADDR, CMDLINE_MAX_SIZE as u64)?;
    mem.check_range(MP_TABLE_ADDR, mp_total_len as u64)?;
    mem.check_range(ACPI_RSDP_ADDR, ACPI_RSDP_LEN as u64)?;
    mem.check_range(ACPI_XSDT_ADDR, ACPI_XSDT_LEN as u64)?;
    mem.check_range(ACPI_FADT_ADDR, ACPI_FADT_LEN as u64)?;
    mem.check_range(ACPI_DSDT_ADDR, ACPI_DSDT_LEN as u64)?;
    mem.check_range(ACPI_MADT_ADDR, madt_total_len as u64)?;

    let (ramdisk_image, ramdisk_size) = match cfg.initrd {
        Some(bytes) if !bytes.is_empty() => {
            let size = bytes.len() as u64;
            let addr = initrd_address(regions[0].1, cfg.kernel, size)?;
            mem.write(addr, bytes)?;
            (addr.raw() as u32, size as u32)
        }
        _ => (0, 0),
    };
    write_gdt(mem)?;
    write_page_tables(mem)?;
    write_cmdline(mem, cfg.cmdline)?;
    write_boot_params(mem, &regions, ramdisk_image, ramdisk_size)?;
    write_mp_table(mem, cfg.vcpus)?;
    write_acpi_tables(mem, cfg.vcpus)?;

    Ok(BootEntry {
        rip: k_entry,
        rsi: BOOT_PARAMS_ADDR.raw(),
        rsp: INITIAL_STACK_TOP.raw(),
        cr3: PML4_ADDR.raw(),
        gdt_base: GDT_ADDR.raw(),
        gdt_limit: GDT_LIMIT,
    })
}

/// Formats `virtio_mmio.device=4K@<base>:<irq>` command-line arguments in order for 4 KiB
/// virtio-mmio devices (`drivers/virtio/virtio_mmio.c:42-50,665-696`).
pub fn virtio_mmio_cmdline(devices: &[(u64, u32)]) -> String {
    let mut out = String::new();
    for (idx, &(base, irq)) in devices.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let _ = write!(out, "virtio_mmio.device=4K@0x{base:x}:{irq}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

    use crate::x86_64::layout::{
        HIGH_RAM_START, MIN_RAM_BYTES, MMIO_WINDOW_START, RAM_ALIGN, virtio_mmio_addr,
    };

    fn alloc_ram(bytes: usize) -> Arc<GuestRam> {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(bytes).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        host.release_region(region.id).expect("release_region");
        Arc::new(ram)
    }

    fn make_low_mem(bytes: usize) -> GuestMemory {
        GuestMemory::new([(GuestAddress(0), alloc_ram(bytes))]).expect("GuestMemory::new")
    }

    fn sample_kernel() -> LoadedKernel {
        LoadedKernel {
            entry: GuestAddress(0x100_0000),
            start: GuestAddress(0x100_0000),
            end: GuestAddress(0x110_0000),
        }
    }

    fn read_u16_le(mem: &GuestMemory, addr: u64) -> u16 {
        let mut b = [0u8; 2];
        mem.read(GuestAddress(addr), &mut b).expect("read u16");
        u16::from_le_bytes(b)
    }

    fn read_u32_le(mem: &GuestMemory, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        mem.read(GuestAddress(addr), &mut b).expect("read u32");
        u32::from_le_bytes(b)
    }

    fn read_u64_le(mem: &GuestMemory, addr: u64) -> u64 {
        let mut b = [0u8; 8];
        mem.read(GuestAddress(addr), &mut b).expect("read u64");
        u64::from_le_bytes(b)
    }

    fn walk_page_tables(mem: &GuestMemory, cr3: u64, va: u64) -> Option<u64> {
        let pml4_idx = (va >> 39) & 0x1ff;
        let pdpt_idx = (va >> 30) & 0x1ff;
        let pd_idx = (va >> 21) & 0x1ff;

        let pml4e = read_u64_le(mem, cr3 + pml4_idx * 8);
        if (pml4e & PAGE_PRESENT) == 0 {
            return None;
        }
        assert_ne!(pml4e & PAGE_RW, 0);
        let pdpt_base = pml4e & 0x000f_ffff_ffff_f000;

        let pdpte = read_u64_le(mem, pdpt_base + pdpt_idx * 8);
        if (pdpte & PAGE_PRESENT) == 0 {
            return None;
        }
        assert_ne!(pdpte & PAGE_RW, 0);
        let pd_base = pdpte & 0x000f_ffff_ffff_f000;

        let pde = read_u64_le(mem, pd_base + pd_idx * 8);
        if (pde & PAGE_PRESENT) == 0 {
            return None;
        }
        assert_ne!(pde & PAGE_RW, 0);
        assert_ne!(pde & PAGE_PSE, 0);
        let page_base = pde & 0x000f_ffff_ffe0_0000;
        Some(page_base | (va & 0x1f_ffff))
    }

    struct DecodedGdtEntry {
        base: u32,
        limit: u32,
        seg_type: u8,
        s: u8,
        dpl: u8,
        p: u8,
        l: u8,
        d: u8,
        g: u8,
    }

    fn decode_gdt_entry(raw: u64) -> DecodedGdtEntry {
        let limit0 = (raw & 0xffff) as u32;
        let base0 = ((raw >> 16) & 0xffff) as u32;
        let base1 = ((raw >> 32) & 0xff) as u32;
        let access = ((raw >> 40) & 0xff) as u8;
        let flags_limit1 = ((raw >> 48) & 0xff) as u8;
        let base2 = ((raw >> 56) & 0xff) as u32;

        DecodedGdtEntry {
            base: base0 | (base1 << 16) | (base2 << 24),
            limit: limit0 | (u32::from(flags_limit1 & 0x0f) << 16),
            seg_type: access & 0x0f,
            s: (access >> 4) & 0x1,
            dpl: (access >> 5) & 0x3,
            p: (access >> 7) & 0x1,
            l: (flags_limit1 >> 5) & 0x1,
            d: (flags_limit1 >> 6) & 0x1,
            g: (flags_limit1 >> 7) & 0x1,
        }
    }

    fn parse_e820(mem: &GuestMemory, bp_addr: u64) -> Vec<(u64, u64, u32)> {
        let mut count_buf = [0u8; 1];
        mem.read(GuestAddress(bp_addr + 0x1e8), &mut count_buf) // e820_entries
            .expect("read e820_entries");
        let count = usize::from(count_buf[0]);
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let off = bp_addr + 0x2d0 + (i as u64) * 20; // e820_table, entry size 20
            let addr = read_u64_le(mem, off); // boot_e820_entry.addr
            let size = read_u64_le(mem, off + 8); // boot_e820_entry.size
            let ty = read_u32_le(mem, off + 16); // boot_e820_entry.type
            out.push((addr, size, ty));
        }
        out
    }

    #[test]
    fn initial_ram_disk_at_top_of_low_ram_is_named_in_boot_params() {
        let mem = make_low_mem(MIN_RAM_BYTES as usize);
        let bytes = [0xa5; 4097];
        let cfg = BootConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 1,
            cmdline: "",
            initrd: Some(&bytes),
            kernel: sample_kernel(),
        };
        let bp = write_boot_data(&mem, &cfg).expect("write boot data").rsi;
        let image = u64::from(read_u32_le(&mem, bp + 0x218));
        assert_eq!(image, MIN_RAM_BYTES - 8192);
        assert_eq!(read_u32_le(&mem, bp + 0x21c), bytes.len() as u32);
        assert_eq!(read_u64_le(&mem, bp + 0xc0), 0); // ext_ramdisk_image and ext_ramdisk_size
        let mut copy = [0; 4097];
        mem.read(GuestAddress(image), &mut copy).unwrap();
        assert_eq!(copy, bytes);
    }

    #[test]
    fn initial_ram_disk_uses_space_below_kernel_or_refuses_before_writing() {
        let mem = make_low_mem(2 * 1024 * 1024);
        let bytes = [0x55; 4097];
        let mut cfg = BootConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 1,
            cmdline: "",
            initrd: Some(&bytes),
            kernel: LoadedKernel {
                start: GuestAddress(LOW_MEM_RESERVED_END + 4096),
                end: GuestAddress(MIN_RAM_BYTES - 4096),
                entry: GuestAddress(LOW_MEM_RESERVED_END + 8192),
            },
        };
        assert_eq!(write_boot_data(&mem, &cfg), Err(Error::InitrdTooLarge));
        assert_eq!(read_u32_le(&mem, BOOT_PARAMS_ADDR.raw() + 0x202), 0);

        cfg.kernel.start = cfg.kernel.entry;
        let bp = write_boot_data(&mem, &cfg).expect("fit below kernel").rsi;
        assert_eq!(read_u32_le(&mem, bp + 0x218), LOW_MEM_RESERVED_END as u32);
    }

    #[test]
    fn initial_ram_disk_stays_below_the_address_linux_advertises() {
        // 2 GiB and 2 MiB of RAM; `initrd_addr_max` in the kernel's header is 0x7fff_ffff.
        let ram_bytes = 0x8020_0000;
        let mem = make_low_mem(ram_bytes as usize);
        let bytes = [0x3c; 4097];
        let cfg = BootConfig {
            ram_bytes,
            vcpus: 1,
            cmdline: "",
            initrd: Some(&bytes),
            kernel: sample_kernel(),
        };
        let bp = write_boot_data(&mem, &cfg).expect("write boot data").rsi;
        let image = u64::from(read_u32_le(&mem, bp + 0x218));
        assert_eq!(image, 0x7fff_e000);
        let mut copy = [0; 4097];
        mem.read(GuestAddress(image), &mut copy).unwrap();
        assert_eq!(copy, bytes);
    }

    #[test]
    fn page_tables_identity_map_first_1gib_and_unmap_above() {
        let mem = make_low_mem(2 * 1024 * 1024);
        let cfg = BootConfig {
            ram_bytes: 256 * 1024 * 1024,
            vcpus: 1,
            cmdline: "console=hvc0",
            initrd: None,
            kernel: sample_kernel(),
        };
        let entry = write_boot_data(&mem, &cfg).expect("write_boot_data");
        assert_eq!(entry.cr3, PML4_ADDR.raw());
        assert_eq!(entry.rsp, INITIAL_STACK_TOP.raw());
        assert_eq!(entry.rsi, BOOT_PARAMS_ADDR.raw());
        assert_eq!(entry.rip, cfg.kernel.entry.raw());

        for va in [
            0u64,
            0x500,
            0x7000,
            0x2_0000,
            0x9_fc00,
            0x10_0000,
            0x100_0000,
            0x1f_ffff,
            0x20_0000,
            0x3fe0_0000,
            0x3fff_ffff, // last byte of 1 GiB
        ] {
            assert_eq!(walk_page_tables(&mem, entry.cr3, va), Some(va));
        }
        assert_eq!(walk_page_tables(&mem, entry.cr3, 0x4000_0000), None);
        assert_eq!(walk_page_tables(&mem, entry.cr3, 0x1_0000_0000), None);
    }

    #[test]
    fn gdt_entries_decode_as_64bit_flat_code_and_data() {
        let mem = make_low_mem(2 * 1024 * 1024);
        let cfg = BootConfig {
            ram_bytes: 64 * 1024 * 1024,
            vcpus: 1,
            cmdline: "",
            initrd: None,
            kernel: sample_kernel(),
        };
        let entry = write_boot_data(&mem, &cfg).expect("write_boot_data");
        assert_eq!(entry.gdt_base, GDT_ADDR.raw());
        assert_eq!(entry.gdt_limit, 31);

        // Selectors 0x00 and 0x08 are null.
        assert_eq!(read_u64_le(&mem, entry.gdt_base), 0);
        assert_eq!(read_u64_le(&mem, entry.gdt_base + 8), 0);

        // Selector 0x10 (__BOOT_CS): flat 64-bit execute/read ring-0 code segment.
        let cs = decode_gdt_entry(read_u64_le(&mem, entry.gdt_base + 0x10));
        assert_eq!(cs.base, 0);
        assert_eq!(cs.limit, 0xfffff);
        assert_eq!(cs.seg_type & 0x0a, 0x0a); // code + readable
        assert_eq!(cs.s, 1);
        assert_eq!(cs.dpl, 0);
        assert_eq!(cs.p, 1);
        assert_eq!(cs.l, 1);
        assert_eq!(cs.d, 0); // must be 0 when L=1
        assert_eq!(cs.g, 1);

        // Selector 0x18 (__BOOT_DS): flat read/write ring-0 data segment.
        let ds = decode_gdt_entry(read_u64_le(&mem, entry.gdt_base + 0x18));
        assert_eq!(ds.base, 0);
        assert_eq!(ds.limit, 0xfffff);
        assert_eq!(ds.seg_type & 0x0a, 0x02); // data + writable
        assert_eq!(ds.s, 1);
        assert_eq!(ds.dpl, 0);
        assert_eq!(ds.p, 1);
        assert_eq!(ds.l, 0);
        assert_eq!(ds.d, 1);
        assert_eq!(ds.g, 1);
    }

    #[test]
    fn boot_params_header_cmdline_and_e820_below_and_above_device_window() {
        let mem = make_low_mem(2 * 1024 * 1024);
        let cmdline = "console=hvc0 reboot=k panic=1";

        // Case 1: RAM below device window (256 MiB).
        let ram_low = 256 * 1024 * 1024u64;
        let entry = write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: ram_low,
                vcpus: 1,
                cmdline,
                initrd: None,
                kernel: sample_kernel(),
            },
        )
        .expect("write_boot_data low");

        let bp = entry.rsi;
        assert_eq!(read_u16_le(&mem, bp + 0x1fe), 0xaa55); // hdr.boot_flag
        assert_eq!(
            read_u32_le(&mem, bp + 0x202), // hdr.header
            u32::from_le_bytes(*b"HdrS")
        );
        assert_eq!(read_u16_le(&mem, bp + 0x206), 0x020f); // hdr.version
        let mut type_of_loader = [0u8; 1];
        mem.read(GuestAddress(bp + 0x210), &mut type_of_loader) // hdr.type_of_loader
            .expect("read hdr.type_of_loader");
        assert_eq!(type_of_loader[0], 0xff);
        let mut loadflags = [0u8; 1];
        mem.read(GuestAddress(bp + 0x211), &mut loadflags) // hdr.loadflags
            .expect("read hdr.loadflags");
        assert_eq!(loadflags[0], 0x01); // LOADED_HIGH
        assert_eq!(read_u32_le(&mem, bp + 0x218), 0);
        assert_eq!(read_u32_le(&mem, bp + 0x21c), 0);
        let cmd_ptr = read_u32_le(&mem, bp + 0x228); // hdr.cmd_line_ptr
        assert_eq!(cmd_ptr as u64, CMDLINE_ADDR.raw());

        // Sentinel byte at 0x1ef must remain zero.
        let mut sentinel = [0xffu8; 1];
        mem.read(GuestAddress(bp + 0x1ef), &mut sentinel) // sentinel
            .expect("read sentinel");
        assert_eq!(sentinel[0], 0);

        // Command line bytes and terminating NUL.
        let mut got_cmd = vec![0xffu8; cmdline.len() + 1];
        mem.read(GuestAddress(u64::from(cmd_ptr)), &mut got_cmd)
            .expect("read cmdline");
        assert_eq!(&got_cmd[..cmdline.len()], cmdline.as_bytes());
        assert_eq!(got_cmd[cmdline.len()], 0);

        let e820_low = parse_e820(&mem, bp);
        assert_eq!(
            e820_low,
            vec![
                (0, MP_TABLE_ADDR.raw(), E820_RAM),
                (
                    MP_TABLE_ADDR.raw(),
                    LOW_MEM_RESERVED_END - MP_TABLE_ADDR.raw(),
                    E820_RESERVED,
                ),
                (
                    LOW_MEM_RESERVED_END,
                    ram_low - LOW_MEM_RESERVED_END,
                    E820_RAM,
                ),
            ]
        );
        // Non-overlapping and total coverage equals ram_low.
        let mut prev_end = 0u64;
        let mut total = 0u64;
        for &(addr, size, _) in &e820_low {
            assert!(addr >= prev_end);
            prev_end = addr + size;
            total += size;
        }
        assert_eq!(total, ram_low);

        // Case 2: RAM above device window (5 GiB).
        let ram_high = 5 * 1024 * 1024 * 1024u64;
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: ram_high,
                vcpus: 2,
                cmdline,
                initrd: None,
                kernel: sample_kernel(),
            },
        )
        .expect("write_boot_data high");

        let e820_high = parse_e820(&mem, bp);
        assert_eq!(
            e820_high,
            vec![
                (0, MP_TABLE_ADDR.raw(), E820_RAM),
                (
                    MP_TABLE_ADDR.raw(),
                    LOW_MEM_RESERVED_END - MP_TABLE_ADDR.raw(),
                    E820_RESERVED,
                ),
                (
                    LOW_MEM_RESERVED_END,
                    MMIO_WINDOW_START - LOW_MEM_RESERVED_END,
                    E820_RAM,
                ),
                (HIGH_RAM_START.raw(), ram_high - MMIO_WINDOW_START, E820_RAM,),
            ]
        );
        let mut prev_end = 0u64;
        let mut total = 0u64;
        for &(addr, size, _) in &e820_high {
            assert!(addr >= prev_end);
            prev_end = addr + size;
            total += size;
        }
        assert_eq!(total, ram_high);
    }

    #[test]
    fn mp_table_checksums_entries_and_ids_for_1_2_and_max_vcpus() {
        let mem = make_low_mem(2 * 1024 * 1024);

        for vcpus in [1u8, 2u8, MAX_VCPUS] {
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: 64 * 1024 * 1024,
                    vcpus,
                    cmdline: "",
                    initrd: None,
                    kernel: sample_kernel(),
                },
            )
            .expect("write_boot_data");

            // Read and verify MP Floating Pointer Structure (16 bytes at MP_TABLE_ADDR).
            let mut mpf = [0u8; 16];
            mem.read(MP_TABLE_ADDR, &mut mpf).expect("read mpf");
            assert_eq!(&mpf[0..4], b"_MP_"); // mpf.signature
            let physptr = u32::from_le_bytes(mpf[4..8].try_into().unwrap()); // mpf.physptr
            assert_eq!(u64::from(physptr), MP_TABLE_ADDR.raw() + 16);
            assert_eq!(mpf[8], 1); // mpf.length
            assert_eq!(mpf[9], 4); // mpf.specification
            assert_eq!(mpf.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0); // mpf.checksum at 10
            assert_eq!(mpf[11], 0); // mpf.feature1 = 0 (table present)
            assert_eq!(mpf[12], 0); // mpf.feature2 = 0 (Virtual Wire)

            // Read and verify MP Configuration Table Header (44 bytes) + entries.
            let mut mpc_hdr = [0u8; 44];
            mem.read(GuestAddress(u64::from(physptr)), &mut mpc_hdr)
                .expect("read mpc_hdr");
            assert_eq!(&mpc_hdr[0..4], b"PCMP"); // mpc.signature
            let mpc_len = usize::from(u16::from_le_bytes(mpc_hdr[4..6].try_into().unwrap())); // mpc.length
            assert_eq!(mpc_hdr[6], 4); // mpc.spec
            let entry_count = u16::from_le_bytes(mpc_hdr[34..36].try_into().unwrap()); // mpc.oemcount
            assert_eq!(entry_count, u16::from(vcpus) + 1 + 1 + 16 + 2);
            let lapic = u32::from_le_bytes(mpc_hdr[36..40].try_into().unwrap()); // mpc.lapic
            assert_eq!(lapic, LAPIC_ADDR);

            let mut mpc = vec![0u8; mpc_len];
            mem.read(GuestAddress(u64::from(physptr)), &mut mpc)
                .expect("read full mpc");
            assert_eq!(mpc.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0); // mpc.checksum at 7

            // Walk entries exactly like arch/x86/kernel/mpparse.c:smp_read_mpc.
            let mut cursor = 44usize;
            let mut cpu_ids = Vec::new();
            let mut bus_count = 0usize;
            let mut ioapic_ids = Vec::new();
            let mut intsrc_pairs = Vec::new();
            let mut lint_entries = Vec::new();
            let mut parsed_entries = 0u16;

            while cursor < mpc_len {
                parsed_entries += 1;
                match mpc[cursor] {
                    0 => {
                        // MP_PROCESSOR (20 bytes)
                        let e = &mpc[cursor..cursor + 20];
                        let apicid = e[1]; // mpc_cpu.apicid
                        let apicver = e[2]; // mpc_cpu.apicver
                        let flags = e[3]; // mpc_cpu.cpuflag
                        assert_eq!(apicver, 0x14);
                        if apicid == 0 {
                            assert_eq!(flags, 0x03); // CPU_ENABLED | CPU_BOOTPROCESSOR
                        } else {
                            assert_eq!(flags, 0x01); // CPU_ENABLED
                        }
                        cpu_ids.push(apicid);
                        cursor += 20;
                    }
                    1 => {
                        // MP_BUS (8 bytes)
                        let e = &mpc[cursor..cursor + 8];
                        assert_eq!(e[1], 0); // mpc_bus.busid
                        assert_eq!(&e[2..8], b"ISA   "); // mpc_bus.bustype
                        bus_count += 1;
                        cursor += 8;
                    }
                    2 => {
                        // MP_IOAPIC (8 bytes)
                        let e = &mpc[cursor..cursor + 8];
                        let id = e[1]; // mpc_ioapic.apicid
                        let ver = e[2]; // mpc_ioapic.apicver
                        let flags = e[3]; // mpc_ioapic.flags
                        let addr = u32::from_le_bytes(e[4..8].try_into().unwrap()); // mpc_ioapic.apicaddr
                        assert_eq!(ver, 0x11);
                        assert_eq!(flags, 0x01); // MPC_APIC_USABLE
                        assert_eq!(addr, IOAPIC_ADDR);
                        ioapic_ids.push(id);
                        cursor += 8;
                    }
                    3 => {
                        // MP_INTSRC (8 bytes)
                        let e = &mpc[cursor..cursor + 8];
                        assert_eq!(e[1], 0); // mpc_intsrc.irqtype (mp_INT)
                        assert_eq!(u16::from_le_bytes(e[2..4].try_into().unwrap()), 0); // mpc_intsrc.irqflag
                        assert_eq!(e[4], 0); // mpc_intsrc.srcbus (ISA bus 0)
                        intsrc_pairs.push((e[5], e[6], e[7])); // srcbusirq, dstapic, dstirq
                        cursor += 8;
                    }
                    4 => {
                        // MP_LINTSRC (8 bytes)
                        let e = &mpc[cursor..cursor + 8];
                        assert_eq!(u16::from_le_bytes(e[2..4].try_into().unwrap()), 0); // mpc_lintsrc.irqflag
                        assert_eq!(e[4], 0); // mpc_lintsrc.srcbusid
                        assert_eq!(e[5], 0); // mpc_lintsrc.srcbusirq
                        assert_eq!(e[6], 0xff); // mpc_lintsrc.destapic (MP_APIC_ALL)
                        lint_entries.push((e[1], e[7])); // irqtype, destapiclint
                        cursor += 8;
                    }
                    other => panic!("unexpected MP entry type {other}"),
                }
            }
            assert_eq!(cursor, mpc_len);
            assert_eq!(parsed_entries, entry_count);
            assert_eq!(cpu_ids, (0..vcpus).collect::<Vec<u8>>());
            assert_eq!(bus_count, 1);
            assert_eq!(ioapic_ids.len(), 1);
            let ioapic_id = ioapic_ids[0];
            assert!(
                !cpu_ids.contains(&ioapic_id),
                "I/O APIC id {ioapic_id} collided with CPU ids for {vcpus} vCPUs"
            );
            assert!(cpu_ids.iter().all(|&id| ioapic_id > id));
            assert_ne!(ioapic_id, 0xff);
            assert_eq!(
                intsrc_pairs,
                (0..16u8)
                    .map(|irq| (irq, ioapic_id, irq))
                    .collect::<Vec<_>>()
            );
            assert_eq!(lint_entries, vec![(3, 0), (1, 1)]);
        }
    }

    #[test]
    fn write_boot_data_refusals() {
        let mem = make_low_mem(2 * 1024 * 1024);

        for vcpus in [0, MAX_VCPUS + 1] {
            assert_eq!(
                write_boot_data(
                    &mem,
                    &BootConfig {
                        ram_bytes: MIN_RAM_BYTES,
                        vcpus,
                        cmdline: "",
                        initrd: None,
                        kernel: sample_kernel(),
                    }
                ),
                Err(Error::InvalidVcpuCount)
            );
        }

        // RAM size below minimum / misaligned
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES - RAM_ALIGN,
                    vcpus: 1,
                    cmdline: "",
                    initrd: None,
                    kernel: sample_kernel(),
                }
            ),
            Err(Error::RamTooSmall {
                bytes: MIN_RAM_BYTES - RAM_ALIGN,
                min: MIN_RAM_BYTES,
            })
        );

        // GuestMemory too small to hold boot structures (512 KiB < MP_TABLE_ADDR).
        let tiny_mem = make_low_mem(512 * 1024);
        assert!(matches!(
            write_boot_data(
                &tiny_mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    cmdline: "ok",
                    initrd: None,
                    kernel: sample_kernel(),
                }
            ),
            Err(Error::OutOfRange { .. })
        ));

        // Command line too long (2048 > COMMAND_LINE_SIZE - 1).
        let long_cmd = "a".repeat(CMDLINE_MAX_SIZE);
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    cmdline: &long_cmd,
                    initrd: None,
                    kernel: sample_kernel(),
                }
            ),
            Err(Error::CmdlineTooLong {
                len: CMDLINE_MAX_SIZE,
                max: CMDLINE_MAX_SIZE - 1,
            })
        );
        // Exact maximum length (2047) succeeds.
        let max_cmd = "b".repeat(CMDLINE_MAX_SIZE - 1);
        assert!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    cmdline: &max_cmd,
                    initrd: None,
                    kernel: sample_kernel(),
                }
            )
            .is_ok()
        );

        // Non-ASCII command line.
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    cmdline: "console=hvc0 \u{00e9}",
                    initrd: None,
                    kernel: sample_kernel(),
                }
            ),
            Err(Error::CmdlineNotAscii)
        );

        // Interior NUL in command line.
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    cmdline: "console=hvc0\0extra",
                    initrd: None,
                    kernel: sample_kernel(),
                }
            ),
            Err(Error::CmdlineContainsNul)
        );

        // Kernel overlapping each boot data region.
        let overlaps = [
            ("gdt", 0x0500u64, 0x0600u64),
            ("boot_params", 0x7000, 0x7800),
            ("initial_stack", 0x8000, 0x8800),
            ("page_tables", 0x9000, 0xa000),
            ("cmdline", 0x2_0000, 0x2_0100),
            ("mp_table", 0x9_fc00, 0xa_0000),
        ];
        for (expected_area, start, end) in overlaps {
            assert_eq!(
                write_boot_data(
                    &mem,
                    &BootConfig {
                        ram_bytes: MIN_RAM_BYTES,
                        vcpus: 1,
                        cmdline: "",
                        initrd: None,
                        kernel: LoadedKernel {
                            entry: GuestAddress(start),
                            start: GuestAddress(start),
                            end: GuestAddress(end),
                        },
                    }
                ),
                Err(Error::KernelOverlapsBootData {
                    kernel_start: start,
                    kernel_end: end,
                    area: expected_area,
                })
            );
        }

        // Kernel outside configured RAM.
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    cmdline: "",
                    initrd: None,
                    kernel: LoadedKernel {
                        entry: GuestAddress(MIN_RAM_BYTES),
                        start: GuestAddress(MIN_RAM_BYTES),
                        end: GuestAddress(MIN_RAM_BYTES + 0x1000),
                    },
                }
            ),
            Err(Error::KernelOutsideRam {
                kernel_start: MIN_RAM_BYTES,
                kernel_end: MIN_RAM_BYTES + 0x1000,
            })
        );
    }

    #[test]
    fn kernel_identity_map_limit_accepted_at_1gib_and_refused_above() {
        let mem = make_low_mem(2 * 1024 * 1024);
        let one_gib = 0x4000_0000u64;
        let two_gib = 2 * one_gib;

        // Kernel ending at exactly 1 GiB is accepted when RAM is large enough.
        let at_limit = LoadedKernel {
            entry: GuestAddress(one_gib - 0x10_0000),
            start: GuestAddress(one_gib - 0x10_0000),
            end: GuestAddress(one_gib),
        };
        assert!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: two_gib,
                    vcpus: 1,
                    cmdline: "",
                    initrd: None,
                    kernel: at_limit,
                }
            )
            .is_ok()
        );

        // Kernel ending above 1 GiB is refused before any write to guest memory.
        let sentinel = [0x5au8; 64];
        mem.write(GDT_ADDR, &sentinel).expect("write gdt sentinel");
        mem.write(BOOT_PARAMS_ADDR, &sentinel)
            .expect("write boot_params sentinel");

        let above_limit = LoadedKernel {
            entry: GuestAddress(one_gib - 0x10_0000),
            start: GuestAddress(one_gib - 0x10_0000),
            end: GuestAddress(one_gib + 1),
        };
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: two_gib,
                    vcpus: 1,
                    cmdline: "",
                    initrd: None,
                    kernel: above_limit,
                }
            ),
            Err(Error::KernelAboveIdentityMap {
                end: one_gib + 1,
                limit: one_gib,
            })
        );

        let mut got_gdt = [0u8; 64];
        let mut got_bp = [0u8; 64];
        mem.read(GDT_ADDR, &mut got_gdt).expect("read gdt");
        mem.read(BOOT_PARAMS_ADDR, &mut got_bp)
            .expect("read boot_params");
        assert_eq!(got_gdt, sentinel);
        assert_eq!(got_bp, sentinel);
    }

    #[test]
    fn virtio_mmio_cmdline_formats_zero_one_and_three_devices() {
        assert_eq!(virtio_mmio_cmdline(&[]), "");

        let d0 = virtio_mmio_addr(0).expect("slot 0").raw();
        let d1 = virtio_mmio_addr(1).expect("slot 1").raw();
        let d2 = virtio_mmio_addr(2).expect("slot 2").raw();

        assert_eq!(
            virtio_mmio_cmdline(&[(d0, 5)]),
            "virtio_mmio.device=4K@0xd0000000:5"
        );
        assert_eq!(
            virtio_mmio_cmdline(&[(d0, 5), (d1, 6), (d2, 7)]),
            "virtio_mmio.device=4K@0xd0000000:5 \
             virtio_mmio.device=4K@0xd0001000:6 \
             virtio_mmio.device=4K@0xd0002000:7"
        );
    }

    fn verify_sdt_header(table: &[u8], expected_sig: &[u8; 4], expected_rev: u8) {
        assert!(table.len() >= ACPI_SDT_HEADER_LEN);
        assert_eq!(&table[0..4], expected_sig);
        let declared_len = u32::from_le_bytes(table[4..8].try_into().unwrap()) as usize;
        assert_eq!(declared_len, table.len());
        assert_eq!(table[8], expected_rev);
        assert_eq!(&table[10..16], b"RVISOR");
        assert_eq!(&table[16..24], b"VIVID   ");
        assert_eq!(u32::from_le_bytes(table[24..28].try_into().unwrap()), 1);
        assert_eq!(&table[28..32], b"RVSR");
        assert_eq!(u32::from_le_bytes(table[32..36].try_into().unwrap()), 1);
        assert_eq!(
            table.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)),
            0,
            "invalid checksum for ACPI table {:?}",
            core::str::from_utf8(expected_sig)
        );
    }

    fn verify_gas_io(raw: &[u8], expected_port: u16, expected_bits: u8, expected_access: u8) {
        assert_eq!(raw.len(), 12);
        assert_eq!(raw[0], 1); // SystemIO
        assert_eq!(raw[1], expected_bits);
        assert_eq!(raw[2], 0); // BitOffset
        assert_eq!(raw[3], expected_access);
        assert_eq!(
            u64::from_le_bytes(raw[4..12].try_into().unwrap()),
            u64::from(expected_port)
        );
    }

    #[test]
    fn acpi_tables_rsdp_xsdt_fadt_dsdt_and_madt_for_1_and_max_vcpus() {
        let mem = make_low_mem(2 * 1024 * 1024);

        for vcpus in [1u8, MAX_VCPUS] {
            let entry = write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: 64 * 1024 * 1024,
                    vcpus,
                    cmdline: "",
                    initrd: None,
                    kernel: sample_kernel(),
                },
            )
            .expect("write_boot_data");

            // boot_params.acpi_rsdp_addr at offset 0x070.
            assert_eq!(read_u64_le(&mem, entry.rsi + 0x070), ACPI_RSDP_ADDR.raw());

            // RSDP (36 bytes): v1 and v2 checksums, OEM, revision 2, XSDT pointer.
            let mut rsdp = [0u8; 36];
            mem.read(ACPI_RSDP_ADDR, &mut rsdp).expect("read rsdp");
            assert_eq!(&rsdp[0..8], b"RSD PTR ");
            assert_eq!(
                rsdp[..20].iter().fold(0u8, |acc, &b| acc.wrapping_add(b)),
                0
            );
            assert_eq!(&rsdp[9..15], b"RVISOR");
            assert_eq!(rsdp[15], 2);
            assert_eq!(u32::from_le_bytes(rsdp[16..20].try_into().unwrap()), 0);
            assert_eq!(u32::from_le_bytes(rsdp[20..24].try_into().unwrap()), 36);
            assert_eq!(
                u64::from_le_bytes(rsdp[24..32].try_into().unwrap()),
                ACPI_XSDT_ADDR.raw()
            );
            assert_eq!(rsdp.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)), 0);
            assert_eq!(&rsdp[33..36], &[0, 0, 0]);

            // XSDT (52 bytes): points to FADT and MADT.
            let mut xsdt = [0u8; 52];
            mem.read(ACPI_XSDT_ADDR, &mut xsdt).expect("read xsdt");
            verify_sdt_header(&xsdt, b"XSDT", 1);
            assert_eq!(
                u64::from_le_bytes(xsdt[36..44].try_into().unwrap()),
                ACPI_FADT_ADDR.raw()
            );
            assert_eq!(
                u64::from_le_bytes(xsdt[44..52].try_into().unwrap()),
                ACPI_MADT_ADDR.raw()
            );

            // FADT (276 bytes): PM1a_EVT_BLK, PM1a_CNT_BLK, SMI_CMD=0, SCI_INT=12, RESET_REG.
            let mut fadt = [0u8; 276];
            mem.read(ACPI_FADT_ADDR, &mut fadt).expect("read fadt");
            verify_sdt_header(&fadt, b"FACP", 6);
            assert_eq!(
                u64::from(u32::from_le_bytes(fadt[40..44].try_into().unwrap())),
                ACPI_DSDT_ADDR.raw()
            );
            assert_eq!(
                u16::from_le_bytes(fadt[46..48].try_into().unwrap()),
                ACPI_SCI_IRQ
            );
            assert_eq!(u32::from_le_bytes(fadt[48..52].try_into().unwrap()), 0);
            assert_eq!(
                u32::from_le_bytes(fadt[56..60].try_into().unwrap()),
                u32::from(ACPI_PM1A_EVT_PORT)
            );
            assert_eq!(
                u32::from_le_bytes(fadt[64..68].try_into().unwrap()),
                u32::from(ACPI_PM1A_CNT_PORT)
            );
            assert_eq!(fadt[88], ACPI_PM1_EVT_LEN);
            assert_eq!(fadt[89], ACPI_PM1_CNT_LEN);
            assert_eq!(
                u16::from_le_bytes(fadt[109..111].try_into().unwrap()),
                ACPI_FADT_BOOT_FLAGS
            );
            let flags = u32::from_le_bytes(fadt[112..116].try_into().unwrap());
            assert_eq!(flags, (1 << 4) | (1 << 5) | (1 << 10));
            verify_gas_io(&fadt[116..128], KBD_CMD_PORT, 8, 1);
            assert_eq!(fadt[128], KBD_CMD_RESET);
            assert_eq!(fadt[131], 3);
            assert_eq!(
                u64::from_le_bytes(fadt[140..148].try_into().unwrap()),
                ACPI_DSDT_ADDR.raw()
            );
            verify_gas_io(&fadt[148..160], ACPI_PM1A_EVT_PORT, 32, 2);
            verify_gas_io(&fadt[172..184], ACPI_PM1A_CNT_PORT, 16, 2);

            // DSDT (50 bytes): \_S5 AML payload.
            let mut dsdt = [0u8; 50];
            mem.read(ACPI_DSDT_ADDR, &mut dsdt).expect("read dsdt");
            verify_sdt_header(&dsdt, b"DSDT", 2);
            assert_eq!(
                &dsdt[36..50],
                &[
                    0x08, b'_', b'S', b'5', b'_', 0x12, 0x08, 0x04, 0x0a, 0x05, 0x0a, 0x05, 0x00,
                    0x00
                ]
            );

            // MADT: header, LAPIC address, flags = PCAT_COMPAT, vcpus Type-0 LAPICs, 1 Type-1 I/O APIC.
            let expected_madt_len = 36 + 8 + 8 * usize::from(vcpus) + 12;
            let mut madt = vec![0u8; expected_madt_len];
            mem.read(ACPI_MADT_ADDR, &mut madt).expect("read madt");
            verify_sdt_header(&madt, b"APIC", 3);
            assert_eq!(
                u32::from_le_bytes(madt[36..40].try_into().unwrap()),
                LAPIC_ADDR
            );
            assert_eq!(
                u32::from_le_bytes(madt[40..44].try_into().unwrap()),
                ACPI_MADT_FLAG_PCAT_COMPAT
            );

            let mut cursor = 44usize;
            for cpu_id in 0..vcpus {
                assert_eq!(
                    &madt[cursor..cursor + 8],
                    &[0, 8, cpu_id, cpu_id, 1, 0, 0, 0]
                );
                cursor += 8;
            }
            assert_eq!(&madt[cursor..cursor + 4], &[1, 12, vcpus, 0]);
            assert_eq!(
                u32::from_le_bytes(madt[cursor + 4..cursor + 8].try_into().unwrap()),
                IOAPIC_ADDR
            );
            assert_eq!(
                u32::from_le_bytes(madt[cursor + 8..cursor + 12].try_into().unwrap()),
                0
            );
            assert_eq!(cursor + 12, madt.len());
        }
    }
}
