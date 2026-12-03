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
mod tests {
    use super::*;
    use std::sync::Arc;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

    use crate::arm64::fdt::test_reader::{ParsedFdt, parse_fdt};
    use crate::arm64::layout::{
        MAX_VIRTIO_DEVICES, MIN_RAM_BYTES, virtio_mmio_addr, virtio_mmio_spi,
    };

    fn alloc_ram(bytes: usize) -> Arc<GuestRam> {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(bytes).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        host.release_region(region.id).expect("release_region");
        Arc::new(ram)
    }

    fn make_ram(bytes: usize) -> GuestMemory {
        GuestMemory::new([(RAM_BASE, alloc_ram(bytes))]).expect("GuestMemory::new")
    }

    fn sample_kernel() -> LoadedKernel {
        LoadedKernel {
            entry: RAM_BASE,
            start: RAM_BASE,
            end: GuestAddress(RAM_BASE.raw() + 0x15_0000), // 1.3125 MiB -> DTB at RAM_BASE + 2 MiB
        }
    }

    fn read_dtb(mem: &GuestMemory, addr: u64) -> ParsedFdt {
        let mut hdr = [0u8; 8];
        mem.read(GuestAddress(addr), &mut hdr)
            .expect("read fdt hdr");
        assert_eq!(
            u32::from_be_bytes(hdr[0..4].try_into().unwrap()),
            0xd00d_feed
        );
        let totalsize = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
        assert!(totalsize <= DTB_MAX_SIZE);
        let mut blob = vec![0u8; totalsize];
        mem.read(GuestAddress(addr), &mut blob)
            .expect("read fdt blob");
        parse_fdt(&blob)
    }

    #[test]
    fn single_vcpu_with_serial_and_out_of_order_virtio_devices() {
        let mem = make_ram(8 * 1024 * 1024);
        let ram_bytes = 256 * 1024 * 1024u64;
        let d0 = virtio_mmio_addr(0).unwrap().raw();
        let d1 = virtio_mmio_addr(1).unwrap().raw();
        let d2 = virtio_mmio_addr(2).unwrap().raw();
        let s0 = virtio_mmio_spi(0).unwrap();
        let s1 = virtio_mmio_spi(1).unwrap();
        let s2 = virtio_mmio_spi(2).unwrap();

        let kernel = sample_kernel();
        let entry = write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes,
                mpidrs: &[0],
                cmdline: "console=ttyS0 reboot=k",
                initrd: None,
                kernel,
                // Deliberately out of order.
                virtio_devices: &[(d2, s2), (d0, s0), (d1, s1)],
                serial: true,
            },
        )
        .expect("write_boot_data");

        assert_eq!(entry.pc, kernel.entry.raw());
        assert_eq!(entry.x0, RAM_BASE.raw() + DTB_ALIGN);
        assert_eq!(entry.x0 % 8, 0);
        assert!(entry.x0 >= kernel.end.raw());

        let fdt = read_dtb(&mem, entry.x0);
        assert_eq!(fdt.header.boot_cpuid_phys, 0);

        let root = &fdt.root;
        assert_eq!(root.name, "");
        assert_eq!(root.prop_u32("#address-cells"), Some(2));
        assert_eq!(root.prop_u32("#size-cells"), Some(2));
        assert_eq!(root.prop_str("compatible"), Some("linux,dummy-virt"));
        assert_eq!(root.prop_u32("interrupt-parent"), Some(GIC_PHANDLE));

        let chosen = root.child("chosen").expect("chosen");
        assert_eq!(chosen.prop("linux,initrd-start"), None);
        assert_eq!(chosen.prop("linux,initrd-end"), None);
        assert_eq!(chosen.prop_str("bootargs"), Some("console=ttyS0 reboot=k"));
        assert_eq!(chosen.prop_str("stdout-path"), Some("/serial@9000000"));

        let memory = root.child("memory@40000000").expect("memory");
        assert_eq!(memory.prop_str("device_type"), Some("memory"));
        assert_eq!(
            memory.prop_cells("reg"),
            Some(vec![0, 0x4000_0000, 0, ram_bytes as u32])
        );

        let cpus = root.child("cpus").expect("cpus");
        assert_eq!(cpus.prop_u32("#address-cells"), Some(2));
        assert_eq!(cpus.prop_u32("#size-cells"), Some(0));
        assert_eq!(cpus.child_names(), vec!["cpu@0"]);
        let cpu0 = cpus.child("cpu@0").expect("cpu@0");
        assert_eq!(cpu0.prop_str("device_type"), Some("cpu"));
        assert_eq!(cpu0.prop_str("compatible"), Some("arm,arm-v8"));
        assert_eq!(cpu0.prop_str("enable-method"), Some("psci"));
        assert_eq!(cpu0.prop_cells("reg"), Some(vec![0, 0]));

        let psci = root.child("psci").expect("psci");
        assert_eq!(
            psci.prop_str_list("compatible"),
            Some(vec!["arm,psci-1.0", "arm,psci-0.2"])
        );
        assert_eq!(psci.prop_str("method"), Some("hvc"));

        let intc = root.child("intc@8000000").expect("intc");
        assert_eq!(intc.prop_str("compatible"), Some("arm,gic-v3"));
        assert_eq!(intc.prop_u32("#interrupt-cells"), Some(3));
        assert!(intc.has_empty_prop("interrupt-controller"));
        assert_eq!(intc.prop_u32("phandle"), Some(GIC_PHANDLE));
        assert_eq!(
            intc.prop_cells("reg"),
            Some(vec![
                0,
                0x0800_0000,
                0,
                0x1_0000,
                0,
                0x080a_0000,
                0,
                0x2_0000,
            ])
        );

        let timer = root.child("timer").expect("timer");
        assert_eq!(timer.prop_str("compatible"), Some("arm,armv8-timer"));
        assert_eq!(
            timer.prop_cells("interrupts"),
            Some(vec![
                GIC_PPI, 13, 4, GIC_PPI, 14, 4, GIC_PPI, 11, 4, GIC_PPI, 10, 4,
            ])
        );
        assert!(timer.has_empty_prop("always-on"));

        let serial = root.child("serial@9000000").expect("serial");
        assert_eq!(serial.prop_str("compatible"), Some("ns16550a"));
        assert_eq!(
            serial.prop_cells("reg"),
            Some(vec![0, 0x0900_0000, 0, 0x1000])
        );
        assert_eq!(
            serial.prop_cells("interrupts"),
            Some(vec![GIC_SPI, 0, IRQ_TYPE_EDGE_RISING])
        );
        assert_eq!(serial.prop_u32("clock-frequency"), Some(1_843_200));
        assert_eq!(serial.prop_u32("reg-shift"), Some(0));
        assert_eq!(serial.prop_u32("reg-io-width"), Some(1));

        // Virtio nodes appear in ascending address order despite out-of-order input.
        let virtio_names: Vec<&str> = root
            .child_names()
            .into_iter()
            .filter(|n| n.starts_with("virtio_mmio@"))
            .collect();
        assert_eq!(
            virtio_names,
            vec![
                "virtio_mmio@a000000",
                "virtio_mmio@a001000",
                "virtio_mmio@a002000",
            ]
        );
        for (name, base, spi) in [
            ("virtio_mmio@a000000", d0, s0),
            ("virtio_mmio@a001000", d1, s1),
            ("virtio_mmio@a002000", d2, s2),
        ] {
            let dev = root.child(name).expect("virtio node");
            assert_eq!(dev.prop_str("compatible"), Some("virtio,mmio"));
            assert_eq!(dev.prop_cells("reg"), Some(vec![0, base as u32, 0, 0x1000]));
            assert_eq!(
                dev.prop_cells("interrupts"),
                Some(vec![GIC_SPI, spi, IRQ_TYPE_EDGE_RISING])
            );
            assert!(dev.has_empty_prop("dma-coherent"));
        }
    }

    #[test]
    fn initrd_bytes_and_chosen_range_above_four_gib() {
        const BYTES: &[u8] = b"initial RAM disk";
        let ram_bytes = 4u64 << 30;
        let start = RAM_BASE.raw() + ram_bytes - 0x1_0000;
        let mem = GuestMemory::new([
            (RAM_BASE, alloc_ram(4 << 20)),
            (GuestAddress(start), alloc_ram(0x1_0000)),
        ])
        .expect("GuestMemory::new");
        let kernel = sample_kernel();
        let entry = write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes,
                mpidrs: &[0],
                cmdline: "",
                initrd: Some(BYTES),
                kernel,
                virtio_devices: &[],
                serial: false,
            },
        )
        .expect("write_boot_data");
        assert!(entry.x0 >= kernel.end.raw());
        assert!(start >= entry.x0 + DTB_MAX_SIZE as u64);
        let fdt = read_dtb(&mem, entry.x0);
        let chosen = fdt.root.child("chosen").expect("chosen");
        assert_eq!(chosen.prop_u64("linux,initrd-start"), Some(start));
        assert_eq!(
            chosen.prop_u64("linux,initrd-end"),
            Some(start + BYTES.len() as u64)
        );
        let mut got = [0; BYTES.len()];
        mem.read(GuestAddress(start), &mut got)
            .expect("read initrd");
        assert_eq!(got.as_slice(), BYTES);
    }

    #[test]
    fn only_an_empty_initrd_fits_when_the_dtb_reserves_the_end_of_ram() {
        let dtb_slot = GuestAddress(RAM_BASE.raw() + MIN_RAM_BYTES - DTB_MAX_SIZE as u64);
        let mem =
            GuestMemory::new([(dtb_slot, alloc_ram(DTB_MAX_SIZE))]).expect("GuestMemory::new");
        let sentinel = [0x5c; 0x1000];
        mem.write(dtb_slot, &sentinel).expect("write sentinel");
        let mut cfg = BootConfig {
            ram_bytes: MIN_RAM_BYTES,
            mpidrs: &[0],
            cmdline: "",
            initrd: Some(&[1]),
            kernel: LoadedKernel {
                end: dtb_slot,
                ..sample_kernel()
            },
            virtio_devices: &[],
            serial: false,
        };
        assert_eq!(write_boot_data(&mem, &cfg), Err(Error::InitrdTooLarge));
        let mut got = [0; 0x1000];
        mem.read(dtb_slot, &mut got).expect("read sentinel");
        assert_eq!(got, sentinel);

        cfg.initrd = Some(&[]);
        let entry = write_boot_data(&mem, &cfg).expect("write_boot_data");
        let fdt = read_dtb(&mem, entry.x0);
        let chosen = fdt.root.child("chosen").expect("chosen");
        assert_eq!(chosen.prop("linux,initrd-start"), None);
        assert_eq!(chosen.prop("linux,initrd-end"), None);
    }

    #[test]
    fn multi_vcpu_with_aff1_and_aff3_no_serial_and_exact_2mib_placement() {
        let mem = make_ram(8 * 1024 * 1024);
        let ram_bytes = 5 * 1024 * 1024 * 1024u64; // > 4 GiB exercises high 32-bit size cell
        let mpidrs = [0x0000_0000u64, 0x0000_0100, 0x0000_0101, 0x0001_0000_0203];

        // Kernel ends right on a 2 MiB boundary -> DTB placed directly at kernel.end.
        let kernel = LoadedKernel {
            entry: RAM_BASE,
            start: RAM_BASE,
            end: GuestAddress(RAM_BASE.raw() + DTB_ALIGN),
        };
        let d0 = virtio_mmio_addr(0).unwrap().raw();
        let entry = write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes,
                mpidrs: &mpidrs,
                cmdline: "console=hvc0",
                initrd: None,
                kernel,
                // SPI 0 is allowed for virtio when serial is false.
                virtio_devices: &[(d0, UART_SPI)],
                serial: false,
            },
        )
        .expect("write_boot_data");

        assert_eq!(entry.x0, kernel.end.raw());
        let fdt = read_dtb(&mem, entry.x0);
        let root = &fdt.root;

        let chosen = root.child("chosen").expect("chosen");
        assert_eq!(chosen.prop_str("bootargs"), Some("console=hvc0"));
        assert_eq!(chosen.prop("stdout-path"), None);
        assert!(root.child("serial@9000000").is_none());

        let memory = root.child("memory@40000000").expect("memory");
        assert_eq!(
            memory.prop_cells("reg"),
            Some(vec![
                0,
                0x4000_0000,
                (ram_bytes >> 32) as u32,
                ram_bytes as u32,
            ])
        );

        let cpus = root.child("cpus").expect("cpus");
        assert_eq!(
            cpus.child_names(),
            vec!["cpu@0", "cpu@100", "cpu@101", "cpu@100000203"]
        );
        for (name, mpidr) in [
            ("cpu@0", 0x0000_0000u64),
            ("cpu@100", 0x0000_0100u64),
            ("cpu@101", 0x0000_0101u64),
            ("cpu@100000203", 0x0001_0000_0203u64),
        ] {
            let cpu = cpus.child(name).expect("cpu node");
            assert_eq!(
                cpu.prop_cells("reg"),
                Some(vec![(mpidr >> 32) as u32, mpidr as u32])
            );
        }

        let intc = root.child("intc@8000000").expect("intc");
        assert_eq!(
            intc.prop_cells("reg"),
            Some(vec![
                0,
                0x0800_0000,
                0,
                0x1_0000,
                0,
                0x080a_0000,
                0,
                (mpidrs.len() as u32) * (GIC_REDIST_STRIDE as u32),
            ])
        );

        let v0 = root.child("virtio_mmio@a000000").expect("v0");
        assert_eq!(
            v0.prop_cells("interrupts"),
            Some(vec![GIC_SPI, 0, IRQ_TYPE_EDGE_RISING])
        );
    }

    #[test]
    fn largest_configuration_fits_and_boot_cpu_is_the_first_mpidr() {
        let mem = make_ram(8 * 1024 * 1024);
        let mpidrs: Vec<u64> = (1..=MAX_VCPUS as u64).collect();
        let devices: Vec<(u64, u32)> = (0..MAX_VIRTIO_DEVICES)
            .map(|i| {
                (
                    virtio_mmio_addr(i).unwrap().raw(),
                    virtio_mmio_spi(i).unwrap(),
                )
            })
            .collect();
        let cmdline = "c".repeat(CMDLINE_MAX_SIZE - 1);
        let entry = write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: MIN_RAM_BYTES,
                mpidrs: &mpidrs,
                cmdline: &cmdline,
                initrd: None,
                kernel: sample_kernel(),
                virtio_devices: &devices,
                serial: true,
            },
        )
        .expect("write_boot_data");

        let fdt = read_dtb(&mem, entry.x0);
        assert_eq!(fdt.header.boot_cpuid_phys, 1);
        let cpus = fdt.root.child("cpus").expect("cpus");
        assert_eq!(cpus.child_names().len(), MAX_VCPUS as usize);
        let virtio_nodes = fdt
            .root
            .child_names()
            .iter()
            .filter(|n| n.starts_with("virtio_mmio@"))
            .count();
        assert_eq!(virtio_nodes, MAX_VIRTIO_DEVICES as usize);
    }

    #[test]
    fn validation_failures_leave_ram_untouched() {
        let mem = make_ram(8 * 1024 * 1024);
        let dtb_slot = GuestAddress(RAM_BASE.raw() + DTB_ALIGN);
        let sentinel = vec![0x5cu8; 0x1000];
        mem.write(dtb_slot, &sentinel).expect("write sentinel");

        let check_untouched = || {
            let mut got = vec![0u8; sentinel.len()];
            mem.read(dtb_slot, &mut got).expect("read sentinel");
            assert_eq!(got, sentinel);
        };

        let kernel = sample_kernel();

        // Empty and oversized mpidrs.
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[],
                    cmdline: "",
                    initrd: None,
                    kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::InvalidVcpuCount)
        );
        check_untouched();

        let too_many_mpidrs: Vec<u64> = (0..=(MAX_VCPUS as u64)).collect();
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &too_many_mpidrs,
                    cmdline: "",
                    initrd: None,
                    kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::InvalidVcpuCount)
        );
        check_untouched();

        // MPIDR bit outside affinity fields (e.g. bit 31 RES1 or bit 24 MT).
        for bad_mpidr in [0x8000_0000u64, 0x0100_0000, 1u64 << 40] {
            assert_eq!(
                write_boot_data(
                    &mem,
                    &BootConfig {
                        ram_bytes: MIN_RAM_BYTES,
                        mpidrs: &[0, bad_mpidr],
                        cmdline: "",
                        initrd: None,
                        kernel,
                        virtio_devices: &[],
                        serial: true,
                    }
                ),
                Err(Error::InvalidMpidr { mpidr: bad_mpidr })
            );
            check_untouched();
        }

        // Duplicate MPIDR.
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0, 0x100, 0x100],
                    cmdline: "",
                    initrd: None,
                    kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::DuplicateMpidr { mpidr: 0x100 })
        );
        check_untouched();

        // RAM size refused by ram_regions.
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES - RAM_ALIGN,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::RamTooSmall {
                bytes: MIN_RAM_BYTES - RAM_ALIGN,
                min: MIN_RAM_BYTES,
            })
        );
        check_untouched();

        // Cmdline too long, non-ASCII, interior NUL.
        let long_cmd = "a".repeat(CMDLINE_MAX_SIZE);
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: &long_cmd,
                    initrd: None,
                    kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::CmdlineTooLong {
                len: CMDLINE_MAX_SIZE,
                max: CMDLINE_MAX_SIZE - 1,
            })
        );
        check_untouched();

        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "console=ttyS0 \u{00e9}",
                    initrd: None,
                    kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::CmdlineNotAscii)
        );
        check_untouched();

        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "console=ttyS0\0rest",
                    initrd: None,
                    kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::CmdlineContainsNul)
        );
        check_untouched();

        // Invalid kernel range and kernel outside RAM.
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel: LoadedKernel {
                        entry: RAM_BASE,
                        start: RAM_BASE,
                        end: RAM_BASE,
                    },
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::InvalidKernelRange {
                start: RAM_BASE.raw(),
                end: RAM_BASE.raw(),
                entry: RAM_BASE.raw(),
            })
        );
        check_untouched();

        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel: LoadedKernel {
                        entry: GuestAddress(RAM_BASE.raw() - 0x1000),
                        start: GuestAddress(RAM_BASE.raw() - 0x1000),
                        end: RAM_BASE,
                    },
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::KernelOutsideRam {
                kernel_start: RAM_BASE.raw() - 0x1000,
                kernel_end: RAM_BASE.raw(),
            })
        );
        check_untouched();

        // Virtio address outside window or misaligned.
        for bad_addr in [
            VIRTIO_MMIO_BASE.raw() - VIRTIO_MMIO_SIZE,
            VIRTIO_MMIO_BASE.raw() + 0x100,
            VIRTIO_MMIO_WINDOW_END,
        ] {
            assert_eq!(
                write_boot_data(
                    &mem,
                    &BootConfig {
                        ram_bytes: MIN_RAM_BYTES,
                        mpidrs: &[0],
                        cmdline: "",
                        initrd: None,
                        kernel,
                        virtio_devices: &[(bad_addr, 1)],
                        serial: true,
                    }
                ),
                Err(Error::InvalidVirtioDeviceAddress { addr: bad_addr })
            );
            check_untouched();
        }

        // Duplicate virtio address.
        let d0 = virtio_mmio_addr(0).unwrap().raw();
        let d1 = virtio_mmio_addr(1).unwrap().raw();
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel,
                    virtio_devices: &[(d0, 1), (d0, 2)],
                    serial: true,
                }
            ),
            Err(Error::DuplicateVirtioDeviceAddress { addr: d0 })
        );
        check_untouched();

        // Virtio SPI >= VGIC_SPI_COUNT or colliding with UART when serial is true, or duplicate SPI.
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel,
                    virtio_devices: &[(d0, VGIC_SPI_COUNT)],
                    serial: false,
                }
            ),
            Err(Error::InvalidVirtioDeviceSpi {
                spi: VGIC_SPI_COUNT
            })
        );
        check_untouched();

        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel,
                    virtio_devices: &[(d0, UART_SPI)],
                    serial: true,
                }
            ),
            Err(Error::InvalidVirtioDeviceSpi { spi: UART_SPI })
        );
        check_untouched();

        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel,
                    virtio_devices: &[(d0, 5), (d1, 5)],
                    serial: true,
                }
            ),
            Err(Error::DuplicateVirtioDeviceSpi { spi: 5 })
        );
        check_untouched();

        // Entry outside the kernel, and a kernel past the end of configured RAM.
        for (entry, end, outside_ram) in [
            (RAM_BASE.raw() - 4, RAM_BASE.raw() + 0x1000, false),
            (RAM_BASE.raw() + 0x1000, RAM_BASE.raw() + 0x1000, false),
            (RAM_BASE.raw(), RAM_BASE.raw() + MIN_RAM_BYTES + 1, true),
        ] {
            let res = write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel: LoadedKernel {
                        entry: GuestAddress(entry),
                        start: RAM_BASE,
                        end: GuestAddress(end),
                    },
                    virtio_devices: &[],
                    serial: true,
                },
            );
            if outside_ram {
                assert!(matches!(res, Err(Error::KernelOutsideRam { .. })));
            } else {
                assert!(matches!(res, Err(Error::InvalidKernelRange { .. })));
            }
            check_untouched();
        }

        // No room for DTB after kernel inside configured RAM.
        let ram_end_kernel = LoadedKernel {
            entry: RAM_BASE,
            start: RAM_BASE,
            end: GuestAddress(RAM_BASE.raw() + MIN_RAM_BYTES - 0x1000),
        };
        assert!(matches!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel: ram_end_kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::OutOfRange { .. })
        ));
        check_untouched();

        // GuestMemory too small to cover DTB address.
        let small_mem = make_ram(2 * 1024 * 1024);
        assert!(matches!(
            write_boot_data(
                &small_mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: "",
                    initrd: None,
                    kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            ),
            Err(Error::OutOfRange { .. })
        ));

        // Exact maximum command line length (2047) succeeds.
        let max_cmd = "c".repeat(CMDLINE_MAX_SIZE - 1);
        assert!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    mpidrs: &[0],
                    cmdline: &max_cmd,
                    initrd: None,
                    kernel,
                    virtio_devices: &[],
                    serial: true,
                }
            )
            .is_ok()
        );
    }
}
