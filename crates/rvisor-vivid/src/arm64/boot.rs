//! arm64 Linux direct-boot device tree generation and boot entry setup.

use crate::arm64::fdt::FdtWriter;
use crate::arm64::layout::{
    CMDLINE_MAX_SIZE, GIC_DIST_ADDR, GIC_DIST_SIZE, GIC_REDIST_ADDR, GIC_REDIST_STRIDE, MAX_VCPUS,
    RAM_ALIGN, RAM_BASE, UART_ADDR, UART_SIZE, UART_SPI, VGIC_SPI_COUNT, VIRTIO_MMIO_BASE,
    VIRTIO_MMIO_SIZE, VIRTIO_MMIO_WINDOW_END, initrd_address, ram_regions,
};
use crate::error::Error;
use crate::loader::LoadedKernel;
use crate::mem::{GuestAddress, GuestMemory};

const MPIDR_AFFINITY_MASK: u64 = 0x0000_00ff_00ff_ffff; // ARM Architecture Reference Manual (MPIDR_EL1 Aff3..Aff0)

const DTB_ALIGN: u64 = RAM_ALIGN; // 2 MiB; Documentation/arch/arm64/booting.rst ("Setup the device tree")
const DTB_MAX_SIZE: usize = 2 * 1024 * 1024; // 2 MiB; Documentation/arch/arm64/booting.rst ("Setup the device tree")

const GIC_PHANDLE: u32 = 1; // chosen here (Devicetree Specification v0.4 §2.3.6)
const GIC_SPI: u32 = 0; // include/dt-bindings/interrupt-controller/arm-gic.h (GIC_SPI)
const GIC_PPI: u32 = 1; // include/dt-bindings/interrupt-controller/arm-gic.h (GIC_PPI)
const IRQ_TYPE_EDGE_RISING: u32 = 1; // include/dt-bindings/interrupt-controller/irq.h (IRQ_TYPE_EDGE_RISING)
const IRQ_TYPE_LEVEL_HIGH: u32 = 4; // include/dt-bindings/interrupt-controller/irq.h (IRQ_TYPE_LEVEL_HIGH)

// Architected generic timer PPI numbers (INTID 29, 30, 27, 26 -> PPI 13, 14, 11, 10).
// Documentation/devicetree/bindings/timer/arm,arch_timer.yaml
const TIMER_SEC_PHYS_PPI: u32 = 13;
const TIMER_NONSEC_PHYS_PPI: u32 = 14;
const TIMER_VIRT_PPI: u32 = 11;
const TIMER_HYP_PPI: u32 = 10;

const UART_CLOCK_HZ: u32 = 1_843_200; // standard 16550 oscillator (115200 * 16); Documentation/devicetree/bindings/serial/8250.yaml

const _: () = {
    assert!(DTB_ALIGN.is_multiple_of(8));
};

/// Configuration for writing the arm64 flattened device tree into guest RAM.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BootConfig<'a> {
    /// Total configured guest RAM in bytes.
    pub ram_bytes: u64,
    /// MPIDR affinity value of each vCPU, index = vCPU index (what `Arm64::mpidr` returns).
    pub mpidrs: &'a [u64],
    /// ASCII kernel command line without interior NUL bytes.
    pub cmdline: &'a str,
    /// Optional initial RAM disk.
    pub initrd: Option<&'a [u8]>,
    /// Physical bounds and entry point of the loaded kernel image.
    pub kernel: LoadedKernel,
    /// virtio-mmio devices as `(guest-physical base, SPI number)`.
    pub virtio_devices: &'a [(u64, u32)],
    /// Whether the 8250 at the layout's UART address is present.
    pub serial: bool,
}

/// The register state the boot vCPU starts with.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BootEntry {
    /// Initial program counter (`pc`).
    pub pc: u64,
    /// Initial `x0` register pointing to the flattened device tree.
    pub x0: u64,
}

#[inline]
const fn u64_hi(v: u64) -> u32 {
    (v >> 32) as u32
}

#[inline]
const fn u64_lo(v: u64) -> u32 {
    v as u32
}

fn validate_and_sort_virtio(
    devices: &[(u64, u32)],
    serial: bool,
) -> Result<Vec<(u64, u32)>, Error> {
    let mut sorted = Vec::with_capacity(devices.len());
    for &(base, spi) in devices {
        if base < VIRTIO_MMIO_BASE.raw()
            || base >= VIRTIO_MMIO_WINDOW_END
            || !(base - VIRTIO_MMIO_BASE.raw()).is_multiple_of(VIRTIO_MMIO_SIZE)
        {
            return Err(Error::InvalidVirtioDeviceAddress { addr: base });
        }
        if spi >= VGIC_SPI_COUNT || (serial && spi == UART_SPI) {
            return Err(Error::InvalidVirtioDeviceSpi { spi });
        }
        for &(seen_base, seen_spi) in &sorted {
            if seen_base == base {
                return Err(Error::DuplicateVirtioDeviceAddress { addr: base });
            }
            if seen_spi == spi {
                return Err(Error::DuplicateVirtioDeviceSpi { spi });
            }
        }
        sorted.push((base, spi));
    }
    sorted.sort_by_key(|&(base, _)| base);
    Ok(sorted)
}

fn build_fdt(
    cfg: &BootConfig<'_>,
    virtio_sorted: &[(u64, u32)],
    initrd: Option<(u64, u64)>,
) -> Result<Vec<u8>, Error> {
    let mut w = FdtWriter::new(DTB_MAX_SIZE);

    w.begin_node("")?;
    w.prop_u32("#address-cells", 2)?;
    w.prop_u32("#size-cells", 2)?;
    w.prop_str("compatible", "linux,dummy-virt")?;
    w.prop_u32("interrupt-parent", GIC_PHANDLE)?;

    // /chosen
    w.begin_node("chosen")?;
    w.prop_str("bootargs", cfg.cmdline)?;
    if let Some((start, end)) = initrd {
        w.prop_u64("linux,initrd-start", start)?;
        w.prop_u64("linux,initrd-end", end)?;
    }
    if cfg.serial {
        let stdout = format!("/serial@{:x}", UART_ADDR.raw());
        w.prop_str("stdout-path", &stdout)?;
    }
    w.end_node()?;

    // /memory@40000000
    let mem_node = format!("memory@{:x}", RAM_BASE.raw());
    w.begin_node(&mem_node)?;
    w.prop_str("device_type", "memory")?;
    w.prop_cells(
        "reg",
        &[
            u64_hi(RAM_BASE.raw()),
            u64_lo(RAM_BASE.raw()),
            u64_hi(cfg.ram_bytes),
            u64_lo(cfg.ram_bytes),
        ],
    )?;
    w.end_node()?;

    // /cpus (Documentation/devicetree/bindings/arm/cpus.yaml)
    w.begin_node("cpus")?;
    w.prop_u32("#address-cells", 2)?;
    w.prop_u32("#size-cells", 0)?;
    for &mpidr in cfg.mpidrs {
        let cpu_node = format!("cpu@{mpidr:x}");
        w.begin_node(&cpu_node)?;
        w.prop_str("device_type", "cpu")?;
        w.prop_str("compatible", "arm,arm-v8")?;
        w.prop_str("enable-method", "psci")?;
        w.prop_cells("reg", &[u64_hi(mpidr), u64_lo(mpidr)])?;
        w.end_node()?;
    }
    w.end_node()?;

    // /psci (Documentation/devicetree/bindings/arm/psci.yaml)
    w.begin_node("psci")?;
    w.prop_str_list("compatible", &["arm,psci-1.0", "arm,psci-0.2"])?;
    w.prop_str("method", "hvc")?;
    w.end_node()?;

    // /intc@8000000 (Documentation/devicetree/bindings/interrupt-controller/arm,gic-v3.yaml)
    let redist_size = (cfg.mpidrs.len() as u64)
        .checked_mul(GIC_REDIST_STRIDE)
        .ok_or(Error::InvalidVcpuCount)?;
    let intc_node = format!("intc@{:x}", GIC_DIST_ADDR.raw());
    w.begin_node(&intc_node)?;
    w.prop_str("compatible", "arm,gic-v3")?;
    w.prop_u32("#interrupt-cells", 3)?;
    w.prop_empty("interrupt-controller")?;
    w.prop_cells(
        "reg",
        &[
            u64_hi(GIC_DIST_ADDR.raw()),
            u64_lo(GIC_DIST_ADDR.raw()),
            u64_hi(GIC_DIST_SIZE),
            u64_lo(GIC_DIST_SIZE),
            u64_hi(GIC_REDIST_ADDR.raw()),
            u64_lo(GIC_REDIST_ADDR.raw()),
            u64_hi(redist_size),
            u64_lo(redist_size),
        ],
    )?;
    w.prop_u32("phandle", GIC_PHANDLE)?;
    w.end_node()?;

    // /timer (Documentation/devicetree/bindings/timer/arm,arch_timer.yaml)
    w.begin_node("timer")?;
    w.prop_str("compatible", "arm,armv8-timer")?;
    w.prop_cells(
        "interrupts",
        &[
            GIC_PPI,
            TIMER_SEC_PHYS_PPI,
            IRQ_TYPE_LEVEL_HIGH,
            GIC_PPI,
            TIMER_NONSEC_PHYS_PPI,
            IRQ_TYPE_LEVEL_HIGH,
            GIC_PPI,
            TIMER_VIRT_PPI,
            IRQ_TYPE_LEVEL_HIGH,
            GIC_PPI,
            TIMER_HYP_PPI,
            IRQ_TYPE_LEVEL_HIGH,
        ],
    )?;
    w.prop_empty("always-on")?;
    w.end_node()?;

    // /serial@9000000 (Documentation/devicetree/bindings/serial/8250.yaml)
    // Edge-triggered because interrupts are delivered via Vm::irqfd without a resample fd.
    if cfg.serial {
        let serial_node = format!("serial@{:x}", UART_ADDR.raw());
        w.begin_node(&serial_node)?;
        w.prop_str("compatible", "ns16550a")?;
        w.prop_cells(
            "reg",
            &[
                u64_hi(UART_ADDR.raw()),
                u64_lo(UART_ADDR.raw()),
                u64_hi(UART_SIZE),
                u64_lo(UART_SIZE),
            ],
        )?;
        w.prop_cells("interrupts", &[GIC_SPI, UART_SPI, IRQ_TYPE_EDGE_RISING])?;
        w.prop_u32("clock-frequency", UART_CLOCK_HZ)?;
        w.prop_u32("reg-shift", 0)?;
        w.prop_u32("reg-io-width", 1)?;
        w.end_node()?;
    }

    // /virtio_mmio@<hex base> (Documentation/devicetree/bindings/virtio/mmio.yaml)
    for &(base, spi) in virtio_sorted {
        let dev_node = format!("virtio_mmio@{base:x}");
        w.begin_node(&dev_node)?;
        w.prop_str("compatible", "virtio,mmio")?;
        w.prop_cells(
            "reg",
            &[
                u64_hi(base),
                u64_lo(base),
                u64_hi(VIRTIO_MMIO_SIZE),
                u64_lo(VIRTIO_MMIO_SIZE),
            ],
        )?;
        w.prop_cells("interrupts", &[GIC_SPI, spi, IRQ_TYPE_EDGE_RISING])?;
        w.prop_empty("dma-coherent")?;
        w.end_node()?;
    }

    w.end_node()?;
    // DTB header boot_cpuid_phys is a 32-bit field (Devicetree Specification v0.4 §5.2).
    let boot_cpuid_phys = cfg.mpidrs.first().copied().unwrap_or(0) as u32;
    w.finish(boot_cpuid_phys)
}

/// Builds the arm64 flattened device tree, writes it into `mem` at the first 2 MiB boundary at or
/// after `cfg.kernel.end`, and returns the boot vCPU entry state (`pc` and `x0`).
///
/// All configuration, overlap, alignment, and guest-memory range checks run before any byte is
/// written.
pub fn write_boot_data(mem: &GuestMemory, cfg: &BootConfig<'_>) -> Result<BootEntry, Error> {
    if cfg.mpidrs.is_empty() || cfg.mpidrs.len() > MAX_VCPUS as usize {
        return Err(Error::InvalidVcpuCount);
    }
    for (i, &mpidr) in cfg.mpidrs.iter().enumerate() {
        if (mpidr & !MPIDR_AFFINITY_MASK) != 0 {
            return Err(Error::InvalidMpidr { mpidr });
        }
        if let Some(prev) = cfg.mpidrs.get(..i)
            && prev.contains(&mpidr)
        {
            return Err(Error::DuplicateMpidr { mpidr });
        }
    }

    ram_regions(cfg.ram_bytes)?;
    let ram_end = RAM_BASE.raw() + cfg.ram_bytes;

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
    if k_start < RAM_BASE.raw() || k_end > ram_end {
        return Err(Error::KernelOutsideRam {
            kernel_start: k_start,
            kernel_end: k_end,
        });
    }

    let virtio_sorted = validate_and_sort_virtio(cfg.virtio_devices, cfg.serial)?;
    let rem = k_end % DTB_ALIGN;
    let dtb_addr = if rem == 0 {
        k_end
    } else {
        k_end
            .checked_add(DTB_ALIGN - rem)
            .ok_or(Error::AddressOverflow {
                addr: k_end,
                len: DTB_ALIGN - rem,
            })?
    };
    let initrd = if let Some(bytes) = cfg.initrd.filter(|bytes| !bytes.is_empty()) {
        let floor = dtb_addr + DTB_MAX_SIZE as u64;
        let addr = initrd_address(cfg.ram_bytes, floor, bytes.len() as u64)?;
        mem.check_range(addr, bytes.len() as u64)?;
        Some((addr, bytes))
    } else {
        None
    };
    let initrd_range = initrd.map(|(addr, bytes)| (addr.raw(), addr.raw() + bytes.len() as u64));
    let dtb = build_fdt(cfg, &virtio_sorted, initrd_range)?;
    let dtb_len = u64::try_from(dtb.len()).map_err(|_| Error::FdtTooLarge {
        size: dtb.len(),
        max: DTB_MAX_SIZE,
    })?;
    let dtb_end = dtb_addr
        .checked_add(dtb_len)
        .ok_or(Error::AddressOverflow {
            addr: dtb_addr,
            len: dtb_len,
        })?;
    if dtb_addr < RAM_BASE.raw() || dtb_end > ram_end {
        return Err(Error::OutOfRange {
            addr: dtb_addr,
            len: dtb_len,
        });
    }

    mem.check_range(GuestAddress(dtb_addr), dtb_len)?;
    if let Some((addr, bytes)) = initrd {
        mem.write(addr, bytes)?;
    }
    mem.write(GuestAddress(dtb_addr), &dtb)?;

    Ok(BootEntry {
        pc: k_entry,
        x0: dtb_addr,
    })
}

#[cfg(test)]
#[path = "boot_tests.rs"]
mod tests;
