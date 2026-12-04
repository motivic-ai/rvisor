//! x86-64 Linux 64-bit direct-boot tables and command-line helpers.
//!
//! Linux source references are to v6.1.193.

mod acpi;
mod mp;
#[cfg(test)]
mod tests;

use core::fmt::Write as _;

use crate::error::Error;
use crate::loader::LoadedKernel;
use crate::mem::{GuestAddress, GuestMemory};
use crate::x86_64::layout::{
    ACPI_DSDT_ADDR, ACPI_FADT_ADDR, ACPI_MADT_ADDR, ACPI_RSDP_ADDR, ACPI_XSDT_ADDR,
    BOOT_PARAMS_ADDR, BOOT_PARAMS_SIZE, CMDLINE_ADDR, CMDLINE_MAX_SIZE, GDT_ADDR,
    INITIAL_STACK_TOP, LOW_MEM_RESERVED_END, MIN_RAM_BYTES, MP_TABLE_ADDR, PAGE_TABLE_SIZE,
    PD_ADDR, PDPT_ADDR, PML4_ADDR, initrd_address, ram_regions,
};

use self::acpi::{
    ACPI_DSDT_LEN, ACPI_FADT_LEN, ACPI_RSDP_LEN, ACPI_XSDT_LEN, acpi_madt_len, write_acpi_tables,
};
use self::mp::{MAX_MP_TOTAL_LEN, mp_table_lengths, write_mp_table};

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

const _: () = {
    assert!(PAGE_TABLE_LEN as u64 == PAGE_TABLE_SIZE);
    assert!(BOOT_PARAMS_LEN as u64 == BOOT_PARAMS_SIZE);
    assert!(CMDLINE_PTR as u64 == CMDLINE_ADDR.raw());
    assert!(MP_TABLE_ADDR.raw() + MAX_MP_TOTAL_LEN as u64 <= ACPI_RSDP_ADDR.raw());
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
