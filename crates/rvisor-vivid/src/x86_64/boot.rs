//! x86-64 Linux 64-bit direct-boot tables and command-line helpers.
//!
//! Linux source references are to v6.1.193.

use core::fmt::Write as _;

use crate::error::Error;
use crate::loader::LoadedKernel;
use crate::mem::{GuestAddress, GuestMemory};
use crate::x86_64::layout::{
    BOOT_PARAMS_ADDR, BOOT_PARAMS_SIZE, CMDLINE_ADDR, CMDLINE_MAX_SIZE, GDT_ADDR,
    INITIAL_STACK_TOP, IOAPIC_ADDR, LAPIC_ADDR, LOW_MEM_RESERVED_END, MP_TABLE_ADDR,
    PAGE_TABLE_SIZE, PD_ADDR, PDPT_ADDR, PML4_ADDR, ram_regions,
};

const GDT_ENTRIES: usize = 4; // null, null, __BOOT_CS (0x10), __BOOT_DS (0x18); arch/x86/include/asm/segment.h:22-26
const GDT_SIZE: u64 = (GDT_ENTRIES * 8) as u64;
const GDT_LIMIT: u16 = (GDT_ENTRIES * 8 - 1) as u16; // arch/x86/kernel/head_64.S:659 (GDT_ENTRIES*8-1)
const GDT_BOOT_CS_DESC: u64 = 0x00af_9b00_0000_ffff; // GDT_ENTRY_INIT(0xa09b, 0, 0xfffff); arch/x86/kernel/cpu/common.c:219
const GDT_BOOT_DS_DESC: u64 = 0x00cf_9300_0000_ffff; // GDT_ENTRY_INIT(0xc093, 0, 0xfffff); arch/x86/kernel/cpu/common.c:220

const PAGE_PRESENT: u64 = 1 << 0; // arch/x86/include/asm/pgtable_types.h:10,41 (_PAGE_PRESENT)
const PAGE_RW: u64 = 1 << 1; // arch/x86/include/asm/pgtable_types.h:11,42 (_PAGE_RW)
const PAGE_PSE: u64 = 1 << 7; // arch/x86/include/asm/pgtable_types.h:17,48 (_PAGE_PSE)
const PD_ENTRIES: usize = 512; // 512 * 2 MiB = 1 GiB identity mapping
const TWO_MIB: u64 = 2 * 1024 * 1024;

const INITIAL_STACK_BOTTOM: u64 = BOOT_PARAMS_ADDR.raw() + BOOT_PARAMS_SIZE; // 0x8000
const INITIAL_STACK_END: u64 = PML4_ADDR.raw(); // 0x9000

const BP_E820_ENTRIES_OFF: usize = 0x1e8; // Documentation/x86/zero-page.rst:36, arch/x86/include/uapi/asm/bootparam.h:206
const BP_HDR_BOOT_FLAG_OFF: usize = 0x1fe; // Documentation/x86/boot.rst:195, arch/x86/include/uapi/asm/bootparam.h:74,225
const BP_HDR_HEADER_OFF: usize = 0x202; // Documentation/x86/boot.rst:197, arch/x86/include/uapi/asm/bootparam.h:76,225
const BP_HDR_VERSION_OFF: usize = 0x206; // Documentation/x86/boot.rst:198, arch/x86/include/uapi/asm/bootparam.h:77,225
const BP_HDR_TYPE_OF_LOADER_OFF: usize = 0x210; // Documentation/x86/boot.rst:202, arch/x86/include/uapi/asm/bootparam.h:81,225
const BP_HDR_LOADFLAGS_OFF: usize = 0x211; // Documentation/x86/boot.rst:203, arch/x86/include/uapi/asm/bootparam.h:82,225
const BP_HDR_CMD_LINE_PTR_OFF: usize = 0x228; // Documentation/x86/boot.rst:212, arch/x86/include/uapi/asm/bootparam.h:91,225
const BP_HDR_KERNEL_ALIGNMENT_OFF: usize = 0x230; // Documentation/x86/boot.rst:214, arch/x86/include/uapi/asm/bootparam.h:93,225
const BP_HDR_CMDLINE_SIZE_OFF: usize = 0x238; // Documentation/x86/boot.rst:218, arch/x86/include/uapi/asm/bootparam.h:97,225
const BP_E820_TABLE_OFF: usize = 0x2d0; // Documentation/x86/zero-page.rst:44, arch/x86/include/uapi/asm/e820.h:4

const BOOT_FLAG_MAGIC: u16 = 0xaa55; // Documentation/x86/boot.rst:195,338, arch/x86/boot/header.S:231
const BOOT_HEADER_SIGNATURE: u32 = 0x5372_6448; // "HdrS"; Documentation/x86/boot.rst:241,359, arch/x86/boot/header.S:246
const BOOT_PROTOCOL_VERSION: u16 = 0x020f; // protocol 2.15; arch/x86/boot/header.S:247, Documentation/x86/boot.rst:368
const TYPE_OF_LOADER_UNDEFINED: u8 = 0xff; // Documentation/x86/boot.rst:421,453
const LOADFLAGS_LOADED_HIGH: u8 = 1 << 0; // arch/x86/include/uapi/asm/bootparam.h:27, Documentation/x86/boot.rst:471-474
const KERNEL_ALIGNMENT: u32 = 0x20_0000; // CONFIG_PHYSICAL_ALIGN; arch/x86/Kconfig:2189, arch/x86/boot/header.S:322

const E820_ENTRY_SIZE: usize = 20; // sizeof(struct boot_e820_entry); arch/x86/include/uapi/asm/bootparam.h:142-146
const E820_RAM: u32 = 1; // arch/x86/include/uapi/asm/e820.h:31 (E820_RAM)
const E820_RESERVED: u32 = 2; // arch/x86/include/uapi/asm/e820.h:32 (E820_RESERVED)

const MPF_SIZE: usize = 16; // sizeof(struct mpf_intel); arch/x86/include/asm/mpspec_def.h:22-33, arch/x86/kernel/mpparse.c:566
const MPF_SIGNATURE: [u8; 4] = *b"_MP_"; // SMP_MAGIC_IDENT; arch/x86/include/asm/mpspec_def.h:15,23
const MPF_LENGTH_PARAGRAPHS: u8 = 1; // arch/x86/kernel/mpparse.c:572
const MP_SPEC_1_4: u8 = 4; // arch/x86/kernel/mpparse.c:157,575
const MPF_PHYSPTR_OFF: usize = 4; // arch/x86/include/asm/mpspec_def.h:24
const MPF_LENGTH_OFF: usize = 8; // arch/x86/include/asm/mpspec_def.h:25
const MPF_SPEC_OFF: usize = 9; // arch/x86/include/asm/mpspec_def.h:26
const MPF_CHECKSUM_OFF: usize = 10; // arch/x86/include/asm/mpspec_def.h:27

const MPC_HEADER_SIZE: usize = 44; // sizeof(struct mpc_table); arch/x86/include/asm/mpspec_def.h:37-49
const MPC_SIGNATURE: [u8; 4] = *b"PCMP"; // arch/x86/include/asm/mpspec_def.h:35,38
const MPC_OEM_ID: [u8; 8] = *b"RVISOR  "; // arch/x86/include/asm/mpspec_def.h:42
const MPC_PRODUCT_ID: [u8; 12] = *b"VIVID       "; // arch/x86/include/asm/mpspec_def.h:43
const MPC_LENGTH_OFF: usize = 4; // arch/x86/include/asm/mpspec_def.h:39
const MPC_SPEC_OFF: usize = 6; // arch/x86/include/asm/mpspec_def.h:40
const MPC_CHECKSUM_OFF: usize = 7; // arch/x86/include/asm/mpspec_def.h:41
const MPC_OEM_OFF: usize = 8; // arch/x86/include/asm/mpspec_def.h:42
const MPC_PRODUCT_OFF: usize = 16; // arch/x86/include/asm/mpspec_def.h:43
const MPC_ENTRY_COUNT_OFF: usize = 34; // arch/x86/include/asm/mpspec_def.h:46 (oemcount / MP 1.4 entry count)
const MPC_LAPIC_OFF: usize = 36; // arch/x86/include/asm/mpspec_def.h:47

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

fn put_u8(buf: &mut [u8], off: usize, val: u8) -> Result<(), Error> {
    let slot = buf
        .get_mut(off)
        .ok_or(Error::BootDataEncoding("u8 offset out of bounds"))?;
    *slot = val;
    Ok(())
}

fn put_u16(buf: &mut [u8], off: usize, val: u16) -> Result<(), Error> {
    let end = off
        .checked_add(2)
        .ok_or(Error::BootDataEncoding("u16 offset overflow"))?;
    let dst = buf
        .get_mut(off..end)
        .ok_or(Error::BootDataEncoding("u16 slice out of bounds"))?;
    dst.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

fn put_u32(buf: &mut [u8], off: usize, val: u32) -> Result<(), Error> {
    let end = off
        .checked_add(4)
        .ok_or(Error::BootDataEncoding("u32 offset overflow"))?;
    let dst = buf
        .get_mut(off..end)
        .ok_or(Error::BootDataEncoding("u32 slice out of bounds"))?;
    dst.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

fn put_u64(buf: &mut [u8], off: usize, val: u64) -> Result<(), Error> {
    let end = off
        .checked_add(8)
        .ok_or(Error::BootDataEncoding("u64 offset overflow"))?;
    let dst = buf
        .get_mut(off..end)
        .ok_or(Error::BootDataEncoding("u64 slice out of bounds"))?;
    dst.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

fn put_bytes(buf: &mut [u8], off: usize, src: &[u8]) -> Result<(), Error> {
    let end = off
        .checked_add(src.len())
        .ok_or(Error::BootDataEncoding("byte slice offset overflow"))?;
    let dst = buf
        .get_mut(off..end)
        .ok_or(Error::BootDataEncoding("byte slice out of bounds"))?;
    dst.copy_from_slice(src);
    Ok(())
}

fn mp_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

fn mp_table_total_len(vcpus: u8) -> Result<(usize, usize), Error> {
    let cpu_bytes = usize::from(vcpus)
        .checked_mul(MPC_CPU_SIZE)
        .ok_or(Error::BootDataEncoding("mp cpu table length overflow"))?;
    let intsrc_bytes = usize::from(ISA_IRQ_COUNT)
        .checked_mul(MPC_INTSRC_SIZE)
        .ok_or(Error::BootDataEncoding("mp intsrc length overflow"))?;
    let lint_bytes = LINT_COUNT
        .checked_mul(MPC_LINTSRC_SIZE)
        .ok_or(Error::BootDataEncoding("mp lintsrc length overflow"))?;
    let mpc_len = MPC_HEADER_SIZE
        .checked_add(cpu_bytes)
        .and_then(|v| v.checked_add(MPC_BUS_SIZE))
        .and_then(|v| v.checked_add(MPC_IOAPIC_SIZE))
        .and_then(|v| v.checked_add(intsrc_bytes))
        .and_then(|v| v.checked_add(lint_bytes))
        .ok_or(Error::BootDataEncoding("mpc table length overflow"))?;
    let total_len = MPF_SIZE
        .checked_add(mpc_len)
        .ok_or(Error::BootDataEncoding("mp table total length overflow"))?;
    Ok((mpc_len, total_len))
}

fn ranges_overlap(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

fn write_gdt(mem: &GuestMemory) -> Result<(), Error> {
    let mut gdt = [0u8; GDT_ENTRIES * 8];
    put_u64(&mut gdt, 0, 0)?;
    put_u64(&mut gdt, 8, 0)?;
    put_u64(&mut gdt, 16, GDT_BOOT_CS_DESC)?;
    put_u64(&mut gdt, 24, GDT_BOOT_DS_DESC)?;
    mem.write(GDT_ADDR, &gdt)
}

fn write_page_tables(mem: &GuestMemory) -> Result<(), Error> {
    let table_len = usize::try_from(PAGE_TABLE_SIZE)
        .map_err(|_| Error::BootDataEncoding("page table size overflow"))?;

    let mut pml4 = vec![0u8; table_len];
    put_u64(&mut pml4, 0, PDPT_ADDR.raw() | PAGE_PRESENT | PAGE_RW)?;
    mem.write(PML4_ADDR, &pml4)?;

    let mut pdpt = vec![0u8; table_len];
    put_u64(&mut pdpt, 0, PD_ADDR.raw() | PAGE_PRESENT | PAGE_RW)?;
    mem.write(PDPT_ADDR, &pdpt)?;

    let mut pd = vec![0u8; table_len];
    for i in 0..PD_ENTRIES {
        let phys = (i as u64)
            .checked_mul(TWO_MIB)
            .ok_or(Error::BootDataEncoding("pd physical address overflow"))?;
        let entry = phys | PAGE_PRESENT | PAGE_RW | PAGE_PSE;
        let off = i
            .checked_mul(8)
            .ok_or(Error::BootDataEncoding("pd offset overflow"))?;
        put_u64(&mut pd, off, entry)?;
    }
    mem.write(PD_ADDR, &pd)
}

fn write_cmdline(mem: &GuestMemory, cmdline: &str) -> Result<(), Error> {
    let mut buf = [0u8; CMDLINE_MAX_SIZE];
    put_bytes(&mut buf, 0, cmdline.as_bytes())?;
    mem.write(CMDLINE_ADDR, &buf)
}

fn write_boot_params(mem: &GuestMemory, regions: &[(GuestAddress, u64)]) -> Result<(), Error> {
    let bp_len = usize::try_from(BOOT_PARAMS_SIZE)
        .map_err(|_| Error::BootDataEncoding("boot_params size overflow"))?;
    let mut bp = vec![0u8; bp_len];

    let cmdline_ptr = u32::try_from(CMDLINE_ADDR.raw())
        .map_err(|_| Error::BootDataEncoding("cmd_line_ptr overflows u32"))?;
    let cmdline_max = u32::try_from(CMDLINE_MAX_SIZE - 1)
        .map_err(|_| Error::BootDataEncoding("cmdline_size overflows u32"))?;

    put_u16(&mut bp, BP_HDR_BOOT_FLAG_OFF, BOOT_FLAG_MAGIC)?;
    put_u32(&mut bp, BP_HDR_HEADER_OFF, BOOT_HEADER_SIGNATURE)?;
    put_u16(&mut bp, BP_HDR_VERSION_OFF, BOOT_PROTOCOL_VERSION)?;
    put_u8(&mut bp, BP_HDR_TYPE_OF_LOADER_OFF, TYPE_OF_LOADER_UNDEFINED)?;
    put_u8(&mut bp, BP_HDR_LOADFLAGS_OFF, LOADFLAGS_LOADED_HIGH)?;
    put_u32(&mut bp, BP_HDR_CMD_LINE_PTR_OFF, cmdline_ptr)?;
    put_u32(&mut bp, BP_HDR_KERNEL_ALIGNMENT_OFF, KERNEL_ALIGNMENT)?;
    put_u32(&mut bp, BP_HDR_CMDLINE_SIZE_OFF, cmdline_max)?;

    let &(_, low_len) = regions
        .first()
        .ok_or(Error::BootDataEncoding("missing low RAM region"))?;
    let reserved_size = LOW_MEM_RESERVED_END
        .checked_sub(MP_TABLE_ADDR.raw())
        .ok_or(Error::BootDataEncoding("reserved region underflow"))?;
    let low_above_1m = low_len
        .checked_sub(LOW_MEM_RESERVED_END)
        .ok_or(Error::BootDataEncoding("low RAM below 1 MiB"))?;

    let mut entries: Vec<(u64, u64, u32)> = Vec::with_capacity(4);
    entries.push((0, MP_TABLE_ADDR.raw(), E820_RAM));
    entries.push((MP_TABLE_ADDR.raw(), reserved_size, E820_RESERVED));
    entries.push((LOW_MEM_RESERVED_END, low_above_1m, E820_RAM));
    if let Some(&(high_base, high_len)) = regions.get(1) {
        entries.push((high_base.raw(), high_len, E820_RAM));
    }

    let entry_count = u8::try_from(entries.len())
        .map_err(|_| Error::BootDataEncoding("e820 entry count overflows u8"))?;
    put_u8(&mut bp, BP_E820_ENTRIES_OFF, entry_count)?;

    for (idx, &(addr, size, ty)) in entries.iter().enumerate() {
        let base = idx
            .checked_mul(E820_ENTRY_SIZE)
            .and_then(|v| BP_E820_TABLE_OFF.checked_add(v))
            .ok_or(Error::BootDataEncoding("e820 table offset overflow"))?;
        put_u64(&mut bp, base, addr)?;
        put_u64(&mut bp, base + 8, size)?;
        put_u32(&mut bp, base + 16, ty)?;
    }

    mem.write(BOOT_PARAMS_ADDR, &bp)
}

fn write_mp_table(mem: &GuestMemory, vcpus: u8) -> Result<(), Error> {
    let (mpc_len, total_len) = mp_table_total_len(vcpus)?;
    let mpc_len_u16 = u16::try_from(mpc_len)
        .map_err(|_| Error::BootDataEncoding("mpc table length overflows u16"))?;
    let mpc_phys = MP_TABLE_ADDR
        .raw()
        .checked_add(MPF_SIZE as u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or(Error::BootDataEncoding("mpc physptr overflows u32"))?;

    let mut table = vec![0u8; total_len];

    // MP Floating Pointer Structure (struct mpf_intel) at offset 0.
    put_bytes(&mut table, 0, &MPF_SIGNATURE)?;
    put_u32(&mut table, MPF_PHYSPTR_OFF, mpc_phys)?;
    put_u8(&mut table, MPF_LENGTH_OFF, MPF_LENGTH_PARAGRAPHS)?;
    put_u8(&mut table, MPF_SPEC_OFF, MP_SPEC_1_4)?;
    let mpf_slice = table
        .get(0..MPF_SIZE)
        .ok_or(Error::BootDataEncoding("mpf slice out of bounds"))?;
    let mpf_csum = mp_checksum(mpf_slice);
    put_u8(&mut table, MPF_CHECKSUM_OFF, mpf_csum)?;

    // MP Configuration Table Header (struct mpc_table) at offset MPF_SIZE.
    let mpc = table
        .get_mut(MPF_SIZE..total_len)
        .ok_or(Error::BootDataEncoding("mpc slice out of bounds"))?;
    let entry_count = u16::from(vcpus)
        .checked_add(1 + 1 + u16::from(ISA_IRQ_COUNT) + LINT_COUNT as u16)
        .ok_or(Error::BootDataEncoding("mpc entry count overflow"))?;

    put_bytes(mpc, 0, &MPC_SIGNATURE)?;
    put_u16(mpc, MPC_LENGTH_OFF, mpc_len_u16)?;
    put_u8(mpc, MPC_SPEC_OFF, MP_SPEC_1_4)?;
    put_bytes(mpc, MPC_OEM_OFF, &MPC_OEM_ID)?;
    put_bytes(mpc, MPC_PRODUCT_OFF, &MPC_PRODUCT_ID)?;
    put_u16(mpc, MPC_ENTRY_COUNT_OFF, entry_count)?;
    put_u32(mpc, MPC_LAPIC_OFF, LAPIC_ADDR)?;

    let mut cursor = MPC_HEADER_SIZE;

    // Processor entries: APIC IDs 0..vcpus, CPU 0 marked as boot processor.
    for cpu_id in 0..vcpus {
        let flags = if cpu_id == 0 {
            CPU_ENABLED | CPU_BOOTPROCESSOR
        } else {
            CPU_ENABLED
        };
        put_u8(mpc, cursor, MP_PROCESSOR)?;
        put_u8(mpc, cursor + 1, cpu_id)?;
        put_u8(mpc, cursor + 2, LAPIC_VERSION)?;
        put_u8(mpc, cursor + 3, flags)?;
        put_u32(mpc, cursor + 4, CPU_SIGNATURE_FAMILY_6)?;
        cursor = cursor
            .checked_add(MPC_CPU_SIZE)
            .ok_or(Error::BootDataEncoding("mp cpu cursor overflow"))?;
    }

    // ISA bus entry (bus id 0).
    put_u8(mpc, cursor, MP_BUS)?;
    put_u8(mpc, cursor + 1, 0)?;
    put_bytes(mpc, cursor + 2, &BUSTYPE_ISA)?;
    cursor = cursor
        .checked_add(MPC_BUS_SIZE)
        .ok_or(Error::BootDataEncoding("mp bus cursor overflow"))?;

    // I/O APIC entry: APIC ID = vcpus (strictly above processor IDs 0..=vcpus-1).
    let ioapic_id = vcpus;
    put_u8(mpc, cursor, MP_IOAPIC)?;
    put_u8(mpc, cursor + 1, ioapic_id)?;
    put_u8(mpc, cursor + 2, IOAPIC_VERSION)?;
    put_u8(mpc, cursor + 3, MPC_APIC_USABLE)?;
    put_u32(mpc, cursor + 4, IOAPIC_ADDR)?;
    cursor = cursor
        .checked_add(MPC_IOAPIC_SIZE)
        .ok_or(Error::BootDataEncoding("mp ioapic cursor overflow"))?;

    // I/O interrupt source entries: ISA IRQs 0..=15 routed 1:1 to I/O APIC pins 0..=15.
    for irq in 0..ISA_IRQ_COUNT {
        put_u8(mpc, cursor, MP_INTSRC)?;
        put_u8(mpc, cursor + 1, MP_IRQ_INT)?;
        put_u16(mpc, cursor + 2, MP_IRQ_DEFAULT_FLAGS)?;
        put_u8(mpc, cursor + 4, 0)?;
        put_u8(mpc, cursor + 5, irq)?;
        put_u8(mpc, cursor + 6, ioapic_id)?;
        put_u8(mpc, cursor + 7, irq)?;
        cursor = cursor
            .checked_add(MPC_INTSRC_SIZE)
            .ok_or(Error::BootDataEncoding("mp intsrc cursor overflow"))?;
    }

    // Local interrupt entries: ExtINT -> LINT0, NMI -> LINT1 on all local APICs.
    let lint_types = [MP_IRQ_EXTINT, MP_IRQ_NMI];
    for (lint_pin, &irq_type) in lint_types.iter().enumerate() {
        let pin =
            u8::try_from(lint_pin).map_err(|_| Error::BootDataEncoding("lint pin overflows u8"))?;
        put_u8(mpc, cursor, MP_LINTSRC)?;
        put_u8(mpc, cursor + 1, irq_type)?;
        put_u16(mpc, cursor + 2, MP_IRQ_DEFAULT_FLAGS)?;
        put_u8(mpc, cursor + 4, 0)?;
        put_u8(mpc, cursor + 5, 0)?;
        put_u8(mpc, cursor + 6, MP_APIC_ALL)?;
        put_u8(mpc, cursor + 7, pin)?;
        cursor = cursor
            .checked_add(MPC_LINTSRC_SIZE)
            .ok_or(Error::BootDataEncoding("mp lintsrc cursor overflow"))?;
    }

    if cursor != mpc_len {
        return Err(Error::BootDataEncoding("mpc cursor length mismatch"));
    }

    let mpc_csum = mp_checksum(mpc);
    put_u8(mpc, MPC_CHECKSUM_OFF, mpc_csum)?;

    mem.write(MP_TABLE_ADDR, &table)
}

/// Writes the x86-64 GDT, 1 GiB identity page tables, command line, `boot_params` zero page
/// (including E820 map), and Intel MP 1.4 table into `mem`, and returns the boot vCPU entry state.
///
/// All configuration, overlap, and guest-memory range checks run before any byte is written.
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

    let (_, mp_total_len) = mp_table_total_len(cfg.vcpus)?;
    let mp_total_u64 = u64::try_from(mp_total_len)
        .map_err(|_| Error::BootDataEncoding("mp total length overflows u64"))?;
    let mp_end = MP_TABLE_ADDR
        .raw()
        .checked_add(mp_total_u64)
        .ok_or(Error::BootDataEncoding("mp end overflows u64"))?;
    if mp_end > LOW_MEM_RESERVED_END {
        return Err(Error::BootDataEncoding(
            "mp table exceeds 1 MiB reserved hole",
        ));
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

    mem.check_range(GDT_ADDR, GDT_SIZE)?;
    mem.check_range(BOOT_PARAMS_ADDR, BOOT_PARAMS_SIZE)?;
    mem.check_range(
        GuestAddress(INITIAL_STACK_BOTTOM),
        INITIAL_STACK_END - INITIAL_STACK_BOTTOM,
    )?;
    mem.check_range(PML4_ADDR, PAGE_TABLE_SIZE)?;
    mem.check_range(PDPT_ADDR, PAGE_TABLE_SIZE)?;
    mem.check_range(PD_ADDR, PAGE_TABLE_SIZE)?;
    mem.check_range(CMDLINE_ADDR, CMDLINE_MAX_SIZE as u64)?;
    mem.check_range(MP_TABLE_ADDR, mp_total_u64)?;

    write_gdt(mem)?;
    write_page_tables(mem)?;
    write_cmdline(mem, cfg.cmdline)?;
    write_boot_params(mem, &regions)?;
    write_mp_table(mem, cfg.vcpus)?;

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
        mem.read(
            GuestAddress(bp_addr + BP_E820_ENTRIES_OFF as u64),
            &mut count_buf,
        )
        .expect("read e820_entries");
        let count = usize::from(count_buf[0]);
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let off = bp_addr + (BP_E820_TABLE_OFF + i * E820_ENTRY_SIZE) as u64;
            let addr = read_u64_le(mem, off);
            let size = read_u64_le(mem, off + 8);
            let ty = read_u32_le(mem, off + 16);
            out.push((addr, size, ty));
        }
        out
    }

    #[test]
    fn page_tables_identity_map_first_1gib_and_unmap_above() {
        let mem = make_low_mem(2 * 1024 * 1024);
        let cfg = BootConfig {
            ram_bytes: 256 * 1024 * 1024,
            vcpus: 1,
            cmdline: "console=hvc0",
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
                kernel: sample_kernel(),
            },
        )
        .expect("write_boot_data low");

        let bp = entry.rsi;
        assert_eq!(read_u16_le(&mem, bp + BP_HDR_BOOT_FLAG_OFF as u64), 0xaa55);
        assert_eq!(
            read_u32_le(&mem, bp + BP_HDR_HEADER_OFF as u64),
            u32::from_le_bytes(*b"HdrS")
        );
        assert_eq!(
            read_u16_le(&mem, bp + BP_HDR_VERSION_OFF as u64),
            BOOT_PROTOCOL_VERSION
        );
        let mut loader_and_flags = [0u8; 2];
        mem.read(
            GuestAddress(bp + BP_HDR_TYPE_OF_LOADER_OFF as u64),
            &mut loader_and_flags,
        )
        .expect("read type_of_loader & loadflags");
        assert_eq!(loader_and_flags[0], 0xff);
        assert_eq!(loader_and_flags[1], LOADFLAGS_LOADED_HIGH);
        assert_eq!(
            read_u32_le(&mem, bp + BP_HDR_KERNEL_ALIGNMENT_OFF as u64),
            0x20_0000
        );
        let cmd_ptr = read_u32_le(&mem, bp + BP_HDR_CMD_LINE_PTR_OFF as u64);
        let cmd_max = read_u32_le(&mem, bp + BP_HDR_CMDLINE_SIZE_OFF as u64);
        assert_eq!(cmd_ptr as u64, CMDLINE_ADDR.raw());
        assert_eq!(cmd_max as usize, CMDLINE_MAX_SIZE - 1);

        // Sentinel byte at 0x1ef must remain zero.
        let mut sentinel = [0xffu8; 1];
        mem.read(GuestAddress(bp + 0x1ef), &mut sentinel)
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
                    kernel: sample_kernel(),
                },
            )
            .expect("write_boot_data");

            // Read and verify MP Floating Pointer Structure (16 bytes at MP_TABLE_ADDR).
            let mut mpf = [0u8; MPF_SIZE];
            mem.read(MP_TABLE_ADDR, &mut mpf).expect("read mpf");
            assert_eq!(&mpf[0..4], b"_MP_");
            let physptr = u32::from_le_bytes(mpf[4..8].try_into().unwrap());
            assert_eq!(u64::from(physptr), MP_TABLE_ADDR.raw() + MPF_SIZE as u64);
            assert_eq!(mpf[MPF_LENGTH_OFF], 1);
            assert_eq!(mpf[MPF_SPEC_OFF], 4);
            assert_eq!(mpf.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
            assert_eq!(mpf[11], 0); // feature1 = 0 (table present)
            assert_eq!(mpf[12], 0); // feature2 = 0 (Virtual Wire)

            // Read and verify MP Configuration Table Header + entries.
            let mut mpc_hdr = [0u8; MPC_HEADER_SIZE];
            mem.read(GuestAddress(u64::from(physptr)), &mut mpc_hdr)
                .expect("read mpc_hdr");
            assert_eq!(&mpc_hdr[0..4], b"PCMP");
            let mpc_len = usize::from(u16::from_le_bytes(mpc_hdr[4..6].try_into().unwrap()));
            assert_eq!(mpc_hdr[MPC_SPEC_OFF], 4);
            let entry_count = u16::from_le_bytes(
                mpc_hdr[MPC_ENTRY_COUNT_OFF..MPC_ENTRY_COUNT_OFF + 2]
                    .try_into()
                    .unwrap(),
            );
            assert_eq!(entry_count, u16::from(vcpus) + 1 + 1 + 16 + 2);
            let lapic = u32::from_le_bytes(
                mpc_hdr[MPC_LAPIC_OFF..MPC_LAPIC_OFF + 4]
                    .try_into()
                    .unwrap(),
            );
            assert_eq!(lapic, LAPIC_ADDR);

            let mut mpc = vec![0u8; mpc_len];
            mem.read(GuestAddress(u64::from(physptr)), &mut mpc)
                .expect("read full mpc");
            assert_eq!(mpc.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);

            // Walk entries exactly like arch/x86/kernel/mpparse.c:smp_read_mpc.
            let mut cursor = MPC_HEADER_SIZE;
            let mut cpu_ids = Vec::new();
            let mut bus_count = 0usize;
            let mut ioapic_ids = Vec::new();
            let mut intsrc_pairs = Vec::new();
            let mut lint_entries = Vec::new();
            let mut parsed_entries = 0u16;

            while cursor < mpc_len {
                parsed_entries += 1;
                match mpc[cursor] {
                    MP_PROCESSOR => {
                        let e = &mpc[cursor..cursor + MPC_CPU_SIZE];
                        let apicid = e[1];
                        let apicver = e[2];
                        let flags = e[3];
                        assert_eq!(apicver, LAPIC_VERSION);
                        if apicid == 0 {
                            assert_eq!(flags, CPU_ENABLED | CPU_BOOTPROCESSOR);
                        } else {
                            assert_eq!(flags, CPU_ENABLED);
                        }
                        cpu_ids.push(apicid);
                        cursor += MPC_CPU_SIZE;
                    }
                    MP_BUS => {
                        let e = &mpc[cursor..cursor + MPC_BUS_SIZE];
                        assert_eq!(e[1], 0);
                        assert_eq!(&e[2..8], b"ISA   ");
                        bus_count += 1;
                        cursor += MPC_BUS_SIZE;
                    }
                    MP_IOAPIC => {
                        let e = &mpc[cursor..cursor + MPC_IOAPIC_SIZE];
                        let id = e[1];
                        let ver = e[2];
                        let flags = e[3];
                        let addr = u32::from_le_bytes(e[4..8].try_into().unwrap());
                        assert_eq!(ver, IOAPIC_VERSION);
                        assert_eq!(flags, MPC_APIC_USABLE);
                        assert_eq!(addr, IOAPIC_ADDR);
                        ioapic_ids.push(id);
                        cursor += MPC_IOAPIC_SIZE;
                    }
                    MP_INTSRC => {
                        let e = &mpc[cursor..cursor + MPC_INTSRC_SIZE];
                        assert_eq!(e[1], MP_IRQ_INT);
                        assert_eq!(u16::from_le_bytes(e[2..4].try_into().unwrap()), 0);
                        assert_eq!(e[4], 0); // ISA bus 0
                        intsrc_pairs.push((e[5], e[6], e[7]));
                        cursor += MPC_INTSRC_SIZE;
                    }
                    MP_LINTSRC => {
                        let e = &mpc[cursor..cursor + MPC_LINTSRC_SIZE];
                        assert_eq!(u16::from_le_bytes(e[2..4].try_into().unwrap()), 0);
                        assert_eq!(e[4], 0);
                        assert_eq!(e[5], 0);
                        assert_eq!(e[6], MP_APIC_ALL);
                        lint_entries.push((e[1], e[7]));
                        cursor += MPC_LINTSRC_SIZE;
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
            assert_ne!(ioapic_id, MP_APIC_ALL);
            assert_eq!(
                intsrc_pairs,
                (0..16u8)
                    .map(|irq| (irq, ioapic_id, irq))
                    .collect::<Vec<_>>()
            );
            assert_eq!(lint_entries, vec![(MP_IRQ_EXTINT, 0), (MP_IRQ_NMI, 1)]);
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
}
