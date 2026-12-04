//! x86-64 guest physical memory layout for Linux direct boot.

use crate::error::Error;
use crate::loader::LoadedKernel;
use crate::mem::GuestAddress;

/// Guest physical address of the initial Global Descriptor Table (GDT).
pub const GDT_ADDR: GuestAddress = GuestAddress(0x0500);
/// Guest physical address of `struct boot_params` ("zero page").
pub const BOOT_PARAMS_ADDR: GuestAddress = GuestAddress(0x7000);
/// Size of `struct boot_params` in bytes.
pub const BOOT_PARAMS_SIZE: u64 = 0x1000; // Documentation/x86/boot.rst:951 (4096 bytes)
/// Initial 16-byte-aligned stack pointer top for the boot vCPU.
pub const INITIAL_STACK_TOP: GuestAddress = GuestAddress(0x8ff0);
/// Guest physical address of the 4-level boot PML4 page table.
pub const PML4_ADDR: GuestAddress = GuestAddress(0x9000);
/// Guest physical address of the boot PDPT page table.
pub const PDPT_ADDR: GuestAddress = GuestAddress(0xa000);
/// Guest physical address of the boot 2 MiB page directory.
pub const PD_ADDR: GuestAddress = GuestAddress(0xb000);
/// Byte size of one x86-64 page table level.
pub const PAGE_TABLE_SIZE: u64 = 0x1000;
/// Guest physical address of the NUL-terminated kernel command line buffer.
pub const CMDLINE_ADDR: GuestAddress = GuestAddress(0x2_0000);
/// Maximum kernel command line buffer size in bytes, including terminating NUL.
pub const CMDLINE_MAX_SIZE: usize = 2048; // arch/x86/include/asm/setup.h:7 (COMMAND_LINE_SIZE)
/// Guest physical address of the Intel MP 1.4 floating pointer and configuration table (639 KiB).
pub const MP_TABLE_ADDR: GuestAddress = GuestAddress(0x9_fc00); // arch/x86/kernel/mpparse.c:615 (639 * 0x400)
/// Guest physical address of the ACPI 2.0 Root System Description Pointer (RSDP).
pub const ACPI_RSDP_ADDR: GuestAddress = GuestAddress(0x000e_0000);
/// Guest physical address of the ACPI Extended System Description Table (XSDT).
pub const ACPI_XSDT_ADDR: GuestAddress = GuestAddress(0x000e_0100);
/// Guest physical address of the ACPI Fixed ACPI Description Table (FADT).
pub const ACPI_FADT_ADDR: GuestAddress = GuestAddress(0x000e_0200);
/// Guest physical address of the ACPI Differentiated System Description Table (DSDT).
pub const ACPI_DSDT_ADDR: GuestAddress = GuestAddress(0x000e_0400);
/// Guest physical address of the ACPI Multiple APIC Description Table (MADT).
pub const ACPI_MADT_ADDR: GuestAddress = GuestAddress(0x000e_1000);
/// Exclusive end of the reserved low-memory hole (1 MiB).
pub const LOW_MEM_RESERVED_END: u64 = 0x10_0000; // arch/x86/include/uapi/asm/e820.h:74 (BIOS_END)
/// Exclusive end of where an initial RAM disk may lie: one past the `initrd_addr_max` a 64-bit
/// Linux image puts in its setup header.
pub const INITRD_END_MAX: u64 = 0x8000_0000; // arch/x86/boot/header.S (ramdisk_max, 0x7fffffff)
/// Lowest physical address at which a Linux kernel may be loaded (1 MiB).
pub const KERNEL_MIN_ADDR: GuestAddress = GuestAddress(0x10_0000); // Documentation/x86/boot.rst:474,1194
/// Start of the below-4-GiB MMIO hole in guest RAM (no RAM is placed in
/// `[MMIO_WINDOW_START, MMIO_WINDOW_END)`). Bounds the hole in RAM, not virtio-mmio slots, which
/// stop below [`IOAPIC_ADDR`].
pub const MMIO_WINDOW_START: u64 = 0xd000_0000;
/// Exclusive end of the below-4-GiB MMIO hole in guest RAM (4 GiB). Bounds the hole in RAM, not
/// virtio-mmio slots, which stop below [`IOAPIC_ADDR`].
pub const MMIO_WINDOW_END: u64 = 0x1_0000_0000;
/// Base guest physical address of RAM above the 4 GiB device window.
pub const HIGH_RAM_START: GuestAddress = GuestAddress(MMIO_WINDOW_END);
/// Size in bytes of each virtio-mmio register window.
pub const VIRTIO_MMIO_SIZE: u64 = 0x1000;
/// Default physical address of the x86-64 I/O APIC.
pub const IOAPIC_ADDR: u32 = 0xfec0_0000; // arch/x86/include/asm/apicdef.h:12 (IO_APIC_DEFAULT_PHYS_BASE)
/// Default physical address of the x86-64 Local APIC.
pub const LAPIC_ADDR: u32 = 0xfee0_0000; // arch/x86/include/asm/apicdef.h:13 (APIC_DEFAULT_PHYS_BASE)
/// Minimum supported guest RAM size (32 MiB).
pub const MIN_RAM_BYTES: u64 = 32 * 1024 * 1024;
/// Required guest RAM size alignment (2 MiB).
pub const RAM_ALIGN: u64 = 2 * 1024 * 1024;

/// Legacy i8042 keyboard controller command I/O port.
pub const KBD_CMD_PORT: u16 = 0x64;
/// Command byte written to [`KBD_CMD_PORT`] to pulse CPU reset.
pub const KBD_CMD_RESET: u8 = 0xfe;
/// ACPI `PM1a_EVT_BLK` I/O port base (4 bytes: 2-byte status + 2-byte enable).
pub const ACPI_PM1A_EVT_PORT: u16 = 0x600;
/// Byte length of the ACPI `PM1a_EVT_BLK` register block.
pub const ACPI_PM1_EVT_LEN: u8 = 4;
/// ACPI `PM1a_CNT_BLK` I/O port (2 bytes: `SCI_EN` at bit 0, `SLP_TYP` at bits 12:10, `SLP_EN` at bit 13).
pub const ACPI_PM1A_CNT_PORT: u16 = 0x604;
/// Byte length of the ACPI `PM1a_CNT_BLK` register block.
pub const ACPI_PM1_CNT_LEN: u8 = 2;
/// `SCI_EN` bit in `PM1a_CNT_BLK` (ACPI 6.x, bit 0).
pub const ACPI_PM1_SCI_EN: u16 = 1 << 0;
/// Bit shift of `SLP_TYPx` in `PM1a_CNT_BLK` (ACPI 6.x, bits 12:10).
pub const ACPI_PM1_SLP_TYP_SHIFT: u8 = 10;
/// `SLP_EN` bit in `PM1a_CNT_BLK` (ACPI 6.x, bit 13).
pub const ACPI_PM1_SLP_EN: u16 = 1 << 13;
/// `SLP_TYPx` value advertised by `\_S5` for power-off (`(5 << 10) | SLP_EN = 0x3400`).
pub const ACPI_SLP_TYP_S5: u8 = 5;
/// Unused ISA IRQ advertised as the ACPI SCI interrupt in FADT (disjoint from virtio-mmio IRQs 5, 6, 7, 9, 10, 11).
pub const ACPI_SCI_IRQ: u16 = 12;

/// Returns the guest physical base address of virtio-mmio device `index`, or `None` unless the
/// whole 4 KiB slot ends at or below [`IOAPIC_ADDR`] (`[MMIO_WINDOW_START, IOAPIC_ADDR)`).
pub const fn virtio_mmio_addr(index: u32) -> Option<GuestAddress> {
    let Some(offset) = (index as u64).checked_mul(VIRTIO_MMIO_SIZE) else {
        return None;
    };
    let Some(base) = MMIO_WINDOW_START.checked_add(offset) else {
        return None;
    };
    let Some(end) = base.checked_add(VIRTIO_MMIO_SIZE) else {
        return None;
    };
    if end > IOAPIC_ADDR as u64 {
        return None;
    }
    Some(GuestAddress(base))
}

/// Splits `ram_bytes` of guest RAM into `(base, len)` physical regions around the below-4-GiB MMIO
/// device window (`[MMIO_WINDOW_START, MMIO_WINDOW_END)`).
///
/// Refuses sizes below [`MIN_RAM_BYTES`] (32 MiB), sizes not a multiple of [`RAM_ALIGN`] (2 MiB),
/// and sizes whose split high region would overflow `u64`.
pub fn ram_regions(ram_bytes: u64) -> Result<Vec<(GuestAddress, u64)>, Error> {
    if ram_bytes < MIN_RAM_BYTES {
        return Err(Error::RamTooSmall {
            bytes: ram_bytes,
            min: MIN_RAM_BYTES,
        });
    }
    if !ram_bytes.is_multiple_of(RAM_ALIGN) {
        return Err(Error::RamNotAligned {
            bytes: ram_bytes,
            align: RAM_ALIGN,
        });
    }
    if ram_bytes <= MMIO_WINDOW_START {
        return Ok(vec![(GuestAddress(0), ram_bytes)]);
    }
    let high = ram_bytes
        .checked_sub(MMIO_WINDOW_START)
        .ok_or(Error::RamSizeOverflow { bytes: ram_bytes })?;
    if MMIO_WINDOW_END.checked_add(high).is_none() {
        return Err(Error::RamSizeOverflow { bytes: ram_bytes });
    }
    Ok(vec![
        (GuestAddress(0), MMIO_WINDOW_START),
        (HIGH_RAM_START, high),
    ])
}

/// Where an initial RAM disk of `size` bytes goes: the highest page-aligned address in low RAM
/// that is clear of the kernel, the first 1 MiB and everything at or above [`INITRD_END_MAX`].
/// That it fits says nothing about what the guest kernel still needs free to boot.
pub(super) fn initrd_address(
    low_end: u64,
    kernel: LoadedKernel,
    size: u64,
) -> Result<GuestAddress, Error> {
    const PAGE_SIZE: u64 = 4096;
    let low_end = low_end.min(INITRD_END_MAX);
    for (start, end) in [
        (kernel.end.raw().max(LOW_MEM_RESERVED_END), low_end),
        (LOW_MEM_RESERVED_END, kernel.start.raw().min(low_end)),
    ] {
        if let Some(top) = (end & !(PAGE_SIZE - 1)).checked_sub(size) {
            let addr = top & !(PAGE_SIZE - 1);
            if addr >= start {
                return Ok(GuestAddress(addr));
            }
        }
    }
    Err(Error::InitrdTooLarge)
}

/// Where guest physical memory that is not RAM starts: the first 1 GiB boundary at or above
/// both the end of RAM and [`HIGH_RAM_START`].
pub fn device_memory_start(ram_bytes: u64) -> Option<GuestAddress> {
    const GIB: u64 = 1 << 30;
    let &(base, len) = ram_regions(ram_bytes).ok()?.last()?;
    let end = base.raw().checked_add(len)?.max(HIGH_RAM_START.raw());
    end.checked_next_multiple_of(GIB).map(GuestAddress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_memory_starts_at_a_gib_boundary_above_ram_and_four_gib() {
        const GIB: u64 = 1 << 30;
        assert_eq!(
            device_memory_start(MIN_RAM_BYTES),
            Some(GuestAddress(4 * GIB))
        );
        assert_eq!(
            device_memory_start(MMIO_WINDOW_START),
            Some(GuestAddress(4 * GIB))
        );
        // RAM above the device window continues at 4 GiB.
        assert_eq!(
            device_memory_start(MMIO_WINDOW_START + RAM_ALIGN),
            Some(GuestAddress(5 * GIB))
        );
        assert_eq!(
            device_memory_start(MMIO_WINDOW_START + GIB),
            Some(GuestAddress(5 * GIB))
        );
        assert_eq!(
            device_memory_start(MMIO_WINDOW_START + GIB + RAM_ALIGN),
            Some(GuestAddress(6 * GIB))
        );
        assert_eq!(device_memory_start(0), None);
    }

    #[test]
    fn ram_regions_boundaries_below_at_and_above_device_window() {
        assert_eq!(
            ram_regions(MIN_RAM_BYTES).expect("min"),
            vec![(GuestAddress(0), MIN_RAM_BYTES)]
        );

        let just_below = MMIO_WINDOW_START - RAM_ALIGN;
        assert_eq!(
            ram_regions(just_below).expect("just below"),
            vec![(GuestAddress(0), just_below)]
        );

        assert_eq!(
            ram_regions(MMIO_WINDOW_START).expect("at window"),
            vec![(GuestAddress(0), MMIO_WINDOW_START)]
        );

        let just_above = MMIO_WINDOW_START + RAM_ALIGN;
        assert_eq!(
            ram_regions(just_above).expect("just above"),
            vec![
                (GuestAddress(0), MMIO_WINDOW_START),
                (HIGH_RAM_START, RAM_ALIGN),
            ]
        );

        let five_gib = 5 * 1024 * 1024 * 1024u64;
        assert_eq!(
            ram_regions(five_gib).expect("5 GiB"),
            vec![
                (GuestAddress(0), MMIO_WINDOW_START),
                (HIGH_RAM_START, five_gib - MMIO_WINDOW_START),
            ]
        );
    }

    #[test]
    fn ram_regions_refusals() {
        assert_eq!(
            ram_regions(0),
            Err(Error::RamTooSmall {
                bytes: 0,
                min: MIN_RAM_BYTES,
            })
        );
        assert_eq!(
            ram_regions(MIN_RAM_BYTES - RAM_ALIGN),
            Err(Error::RamTooSmall {
                bytes: MIN_RAM_BYTES - RAM_ALIGN,
                min: MIN_RAM_BYTES,
            })
        );
        assert_eq!(
            ram_regions(MIN_RAM_BYTES + 4096),
            Err(Error::RamNotAligned {
                bytes: MIN_RAM_BYTES + 4096,
                align: RAM_ALIGN,
            })
        );

        // First 2 MiB-aligned size whose high region overflows u64:
        // MMIO_WINDOW_END + (bytes - MMIO_WINDOW_START) == 2^64.
        let overflow_boundary = (u64::MAX - (MMIO_WINDOW_END - MMIO_WINDOW_START)) + 1;
        assert!(overflow_boundary.is_multiple_of(RAM_ALIGN));
        assert_eq!(
            ram_regions(overflow_boundary),
            Err(Error::RamSizeOverflow {
                bytes: overflow_boundary,
            })
        );
        assert!(ram_regions(overflow_boundary - RAM_ALIGN).is_ok());

        let max_aligned = !(RAM_ALIGN - 1);
        assert_eq!(
            ram_regions(max_aligned),
            Err(Error::RamSizeOverflow { bytes: max_aligned })
        );
    }

    #[test]
    fn virtio_mmio_slot_addresses() {
        assert_eq!(virtio_mmio_addr(0), Some(GuestAddress(0xd000_0000)));
        assert_eq!(virtio_mmio_addr(1), Some(GuestAddress(0xd000_1000)));
        assert_eq!(virtio_mmio_addr(2), Some(GuestAddress(0xd000_2000)));
        let max_slots = ((u64::from(IOAPIC_ADDR) - MMIO_WINDOW_START) / VIRTIO_MMIO_SIZE) as u32;
        assert_eq!(max_slots, 0x2_ec00);
        assert_eq!(
            virtio_mmio_addr(max_slots - 1),
            Some(GuestAddress(0xfebf_f000))
        );
        assert_eq!(virtio_mmio_addr(max_slots), None);
        assert_eq!(virtio_mmio_addr(u32::MAX), None);
    }
}
