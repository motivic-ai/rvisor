//! arm64 guest physical memory layout for Linux direct boot.

use crate::error::Error;
use crate::mem::GuestAddress;

/// Required alignment for GICv3 distributor and redistributor regions (64 KiB).
pub const GIC_ALIGN: u64 = 0x1_0000; // Documentation/virt/kvm/devices/arm-vgic-v3.rst (KVM_VGIC_V3_ADDR_TYPE_*)
/// Guest physical base address of the GICv3 distributor.
pub const GIC_DIST_ADDR: GuestAddress = GuestAddress(0x0800_0000); // chosen here
/// Byte length of the GICv3 distributor MMIO window (64 KiB).
pub const GIC_DIST_SIZE: u64 = 0x1_0000; // Documentation/virt/kvm/devices/arm-vgic-v3.rst (KVM_VGIC_V3_ADDR_TYPE_DIST)
/// Guest physical base address of the contiguous GICv3 redistributor window.
pub const GIC_REDIST_ADDR: GuestAddress = GuestAddress(0x080a_0000); // chosen here
/// Byte stride per vCPU in the GICv3 redistributor window (2 * 64 KiB: RD_base + SGI_base).
pub const GIC_REDIST_STRIDE: u64 = 2 * 0x1_0000; // Documentation/virt/kvm/devices/arm-vgic-v3.rst (KVM_VGIC_V3_ADDR_TYPE_REDIST)
/// Exclusive end of the GICv3 redistributor window.
pub const GIC_REDIST_WINDOW_END: u64 = 0x0900_0000; // chosen here

/// Largest vCPU count that fits in the contiguous GICv3 redistributor window.
pub const MAX_VCPUS: u32 =
    ((GIC_REDIST_WINDOW_END - GIC_REDIST_ADDR.raw()) / GIC_REDIST_STRIDE) as u32;

/// Guest physical base address of the MMIO 8250 UART.
pub const UART_ADDR: GuestAddress = GuestAddress(0x0900_0000); // chosen here
/// Byte length of the MMIO 8250 UART window.
pub const UART_SIZE: u64 = 0x1000; // chosen here
/// GIC SPI number wired to the 8250 UART (INTID 32).
pub const UART_SPI: u32 = 0; // chosen here

/// Guest physical base address of the first virtio-mmio device slot.
pub const VIRTIO_MMIO_BASE: GuestAddress = GuestAddress(0x0a00_0000); // chosen here
/// Byte length of each virtio-mmio device register window.
pub const VIRTIO_MMIO_SIZE: u64 = 0x1000; // chosen here
/// First GIC SPI number assigned to virtio-mmio devices.
pub const VIRTIO_MMIO_FIRST_SPI: u32 = 1; // chosen here
/// Maximum number of virtio-mmio device slots in the layout.
pub const MAX_VIRTIO_DEVICES: u32 = 32; // chosen here
/// Exclusive end of the virtio-mmio device window.
pub const VIRTIO_MMIO_WINDOW_END: u64 =
    VIRTIO_MMIO_BASE.raw() + MAX_VIRTIO_DEVICES as u64 * VIRTIO_MMIO_SIZE;

/// Number of SPIs the platform crate's vGICv3 has; every device SPI is below it.
pub const VGIC_SPI_COUNT: u32 = 96; // rvisor-kernel-platform src/kvm/arm64/machine.rs (SPI_COUNT)

/// Guest physical base address of the single contiguous guest RAM region (1 GiB).
pub const RAM_BASE: GuestAddress = GuestAddress(0x4000_0000); // chosen here
/// Minimum supported guest RAM size (64 MiB).
pub const MIN_RAM_BYTES: u64 = 64 * 1024 * 1024; // chosen here
/// Required guest RAM size and base alignment (2 MiB).
pub const RAM_ALIGN: u64 = 2 * 1024 * 1024; // Documentation/arch/arm64/booting.rst ("Call the kernel image")
/// Exclusive upper physical address limit for guest RAM (40-bit IPA space, 1 TiB).
pub const IPA_LIMIT: u64 = 1u64 << 40; // chosen here

const INITRD_WINDOW_SIZE: u64 = 32 << 30; // Documentation/arch/arm64/booting.rst
const INITRD_ALIGN: u64 = 64 << 10; // largest arm64 guest page size

/// Maximum kernel command line buffer size in bytes, including terminating NUL.
pub const CMDLINE_MAX_SIZE: usize = 2048; // arch/arm64/include/uapi/asm/setup.h (COMMAND_LINE_SIZE)

const _: () = {
    assert!(GIC_DIST_SIZE > 0);
    assert!(GIC_DIST_ADDR.is_aligned(GIC_ALIGN));
    assert!(GIC_REDIST_ADDR.is_aligned(GIC_ALIGN));
    assert!(GIC_DIST_ADDR.raw() + GIC_DIST_SIZE <= GIC_REDIST_ADDR.raw());

    let max_vcpus = (GIC_REDIST_WINDOW_END - GIC_REDIST_ADDR.raw()) / GIC_REDIST_STRIDE;
    assert!(MAX_VCPUS > 0);
    assert!(MAX_VCPUS as u64 == max_vcpus);
    assert!(GIC_REDIST_ADDR.raw() + MAX_VCPUS as u64 * GIC_REDIST_STRIDE <= GIC_REDIST_WINDOW_END);
    assert!(
        GIC_REDIST_ADDR.raw() + (MAX_VCPUS as u64 + 1) * GIC_REDIST_STRIDE > GIC_REDIST_WINDOW_END
    );

    assert!(UART_SIZE > 0);
    assert!(GIC_REDIST_WINDOW_END <= UART_ADDR.raw());
    assert!(UART_ADDR.raw() + UART_SIZE <= VIRTIO_MMIO_BASE.raw());

    assert!(MAX_VIRTIO_DEVICES > 0);
    assert!(VIRTIO_MMIO_SIZE > 0);
    assert!(VIRTIO_MMIO_WINDOW_END <= RAM_BASE.raw());

    assert!(RAM_BASE.is_aligned(RAM_ALIGN));
    assert!(MIN_RAM_BYTES.is_multiple_of(RAM_ALIGN));
    assert!(RAM_BASE.raw() + MIN_RAM_BYTES <= IPA_LIMIT);

    assert!(UART_SPI < VIRTIO_MMIO_FIRST_SPI);
    assert!(VIRTIO_MMIO_FIRST_SPI + MAX_VIRTIO_DEVICES <= VGIC_SPI_COUNT);
};

/// Returns the guest physical base address of virtio-mmio device `index`, or `None` when
/// `index >= MAX_VIRTIO_DEVICES`.
pub const fn virtio_mmio_addr(index: u32) -> Option<GuestAddress> {
    if index >= MAX_VIRTIO_DEVICES {
        return None;
    }
    Some(GuestAddress(
        VIRTIO_MMIO_BASE.raw() + index as u64 * VIRTIO_MMIO_SIZE,
    ))
}

/// Returns the GIC SPI number assigned to virtio-mmio device `index`, or `None` when
/// `index >= MAX_VIRTIO_DEVICES`.
pub const fn virtio_mmio_spi(index: u32) -> Option<u32> {
    if index >= MAX_VIRTIO_DEVICES {
        return None;
    }
    Some(VIRTIO_MMIO_FIRST_SPI + index)
}

/// Returns the single contiguous guest RAM region `(RAM_BASE, ram_bytes)`.
///
/// Refuses sizes below [`MIN_RAM_BYTES`] (64 MiB), sizes not a multiple of [`RAM_ALIGN`] (2 MiB),
/// and sizes whose end exceeds [`IPA_LIMIT`] (`1 << 40`).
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
    let Some(end) = RAM_BASE.raw().checked_add(ram_bytes) else {
        return Err(Error::RamSizeOverflow { bytes: ram_bytes });
    };
    if end > IPA_LIMIT {
        return Err(Error::RamSizeOverflow { bytes: ram_bytes });
    }
    Ok(vec![(RAM_BASE, ram_bytes)])
}

/// Highest aligned address in the kernel's initrd window at or above `floor`.
pub(super) fn initrd_address(ram_bytes: u64, floor: u64, size: u64) -> Result<GuestAddress, Error> {
    let available = ram_bytes.min(INITRD_WINDOW_SIZE);
    let offset = available.checked_sub(size).ok_or(Error::InitrdTooLarge)?;
    let start = RAM_BASE.raw() + (offset & !(INITRD_ALIGN - 1));
    if start < floor {
        return Err(Error::InitrdTooLarge);
    }
    Ok(GuestAddress(start))
}

/// Where guest physical memory that is not RAM starts: the first 1 GiB boundary at or above the
/// end of RAM, or `None` when that boundary is not below [`IPA_LIMIT`].
pub fn device_memory_start(ram_bytes: u64) -> Option<GuestAddress> {
    const GIB: u64 = 1 << 30;
    let &(base, len) = ram_regions(ram_bytes).ok()?.last()?;
    let start = base.raw().checked_add(len)?.checked_next_multiple_of(GIB)?;
    (start < IPA_LIMIT).then_some(GuestAddress(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initrd_at_highest_aligned_address_in_minimum_ram() {
        assert_eq!(
            initrd_address(MIN_RAM_BYTES, RAM_BASE.raw(), 123),
            Ok(GuestAddress(0x43ff_0000))
        );
    }

    #[test]
    fn initrd_can_start_exactly_at_floor() {
        let floor = RAM_BASE.raw() + MIN_RAM_BYTES - INITRD_ALIGN;
        assert_eq!(
            initrd_address(MIN_RAM_BYTES, floor, INITRD_ALIGN),
            Ok(GuestAddress(floor))
        );
        assert_eq!(
            initrd_address(MIN_RAM_BYTES, floor, INITRD_ALIGN + 1),
            Err(Error::InitrdTooLarge)
        );
    }

    #[test]
    fn initrd_stays_within_kernel_window_in_large_ram() {
        assert_eq!(
            initrd_address(u64::MAX, RAM_BASE.raw(), 1),
            Ok(GuestAddress(RAM_BASE.raw() + (32 << 30) - INITRD_ALIGN))
        );
        assert_eq!(
            initrd_address(u64::MAX, 0, u64::MAX),
            Err(Error::InitrdTooLarge)
        );
    }

    #[test]
    fn max_vcpus_fills_redistributor_window() {
        assert_eq!(MAX_VCPUS, 123);
        assert_eq!(
            GIC_REDIST_ADDR.raw() + u64::from(MAX_VCPUS) * GIC_REDIST_STRIDE,
            GIC_REDIST_WINDOW_END
        );
    }

    #[test]
    fn ram_regions_accepts_min_typical_and_max_bounds() {
        assert_eq!(
            ram_regions(MIN_RAM_BYTES).expect("min"),
            vec![(RAM_BASE, MIN_RAM_BYTES)]
        );

        let one_gib = 1024 * 1024 * 1024u64;
        assert_eq!(
            ram_regions(one_gib).expect("1 GiB"),
            vec![(RAM_BASE, one_gib)]
        );

        let max_ram = IPA_LIMIT - RAM_BASE.raw();
        assert!(max_ram.is_multiple_of(RAM_ALIGN));
        assert_eq!(
            ram_regions(max_ram).expect("max"),
            vec![(RAM_BASE, max_ram)]
        );
    }

    #[test]
    fn device_memory_starts_at_a_gib_boundary_above_ram_and_below_the_ipa_limit() {
        const GIB: u64 = 1 << 30;
        assert_eq!(
            device_memory_start(MIN_RAM_BYTES),
            Some(GuestAddress(2 * GIB))
        );
        assert_eq!(device_memory_start(GIB), Some(GuestAddress(2 * GIB)));
        assert_eq!(
            device_memory_start(GIB + RAM_ALIGN),
            Some(GuestAddress(3 * GIB))
        );
        // RAM that ends in the last 1 GiB below the limit leaves no boundary under it.
        let max_ram = IPA_LIMIT - RAM_BASE.raw();
        assert_eq!(
            device_memory_start(max_ram - GIB),
            Some(GuestAddress(IPA_LIMIT - GIB))
        );
        assert_eq!(device_memory_start(max_ram - GIB + RAM_ALIGN), None);
        assert_eq!(device_memory_start(max_ram), None);
        assert_eq!(device_memory_start(0), None);
    }

    #[test]
    fn ram_regions_refuses_small_unaligned_and_above_ipa_limit() {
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

        let just_over = (IPA_LIMIT - RAM_BASE.raw()) + RAM_ALIGN;
        assert_eq!(
            ram_regions(just_over),
            Err(Error::RamSizeOverflow { bytes: just_over })
        );

        let max_aligned = !(RAM_ALIGN - 1);
        assert_eq!(
            ram_regions(max_aligned),
            Err(Error::RamSizeOverflow { bytes: max_aligned })
        );
    }

    #[test]
    fn virtio_mmio_addr_and_spi_at_bounds() {
        assert_eq!(virtio_mmio_addr(0), Some(GuestAddress(0x0a00_0000)));
        assert_eq!(virtio_mmio_addr(1), Some(GuestAddress(0x0a00_1000)));
        assert_eq!(
            virtio_mmio_addr(MAX_VIRTIO_DEVICES - 1),
            Some(GuestAddress(0x0a01_f000))
        );
        assert_eq!(virtio_mmio_addr(MAX_VIRTIO_DEVICES), None);
        assert_eq!(virtio_mmio_addr(u32::MAX), None);

        assert_eq!(virtio_mmio_spi(0), Some(1));
        assert_eq!(virtio_mmio_spi(1), Some(2));
        assert_eq!(
            virtio_mmio_spi(MAX_VIRTIO_DEVICES - 1),
            Some(MAX_VIRTIO_DEVICES)
        );
        assert_eq!(virtio_mmio_spi(MAX_VIRTIO_DEVICES), None);
        assert_eq!(virtio_mmio_spi(u32::MAX), None);
    }
}
