//! arm64 Vivid machine architecture implementation.

use std::io::{Read, Seek};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64BootState, Arm64VcpuConfig, Arm64VmConfig};
use rvisor_kernel_platform::{Kvm, Machine as KvmMachine, MachineArch, SystemEvent, VmExit};

use crate::arm64::boot::{BootConfig, write_boot_data};
use crate::arm64::image::load_image_kernel;
use crate::arm64::layout::{
    GIC_DIST_ADDR, GIC_REDIST_ADDR, IPA_LIMIT, MAX_VCPUS as LAYOUT_MAX_VCPUS, RAM_BASE, UART_ADDR,
    UART_SIZE, VIRTIO_MMIO_SIZE, device_memory_start, ram_regions, virtio_mmio_addr,
    virtio_mmio_spi,
};
use crate::error::Error;
use crate::loader::LoadedKernel;
use crate::machine::{BootParams, ExitAction, SharedState, VividArch};
use crate::mem::{GuestAddress, GuestMemory};
use crate::output::lock_unpoison;
use crate::serial::Serial8250;

pub use crate::machine::{
    AgentChannelConfig, ConsoleConfig, ExitCounters, ExtraDevices, FatalExit, LazyMapped,
    MachineConfig, MachineExit, Mapped, MappedMemory, MappedPrepare, MappedResolver, MappedSink,
};
pub use crate::output::{ConsoleOutput, DEFAULT_OUTPUT_CAPACITY};

/// A validated, loaded arm64 Vivid machine whose vCPUs have not yet been started.
pub type PreparedMachine = crate::machine::PreparedMachine<Arm64>;

/// A running arm64 Vivid machine owning its KVM handles, devices, guest memory, and worker
/// threads (vCPU and device threads).
pub type Arm64Machine = crate::machine::Machine<Arm64>;

const IPA_BITS: u8 = IPA_LIMIT.trailing_zeros() as u8;
const UART_BASE: u64 = UART_ADDR.raw();
const UART_END: u64 = UART_BASE + UART_SIZE;
// `arm64::boot::build_fdt` declares `reg-shift = 0` and `reg-io-width = 1`, placing the 8
// 8250/16550A registers at byte offsets `0..8`.
const UART_REG_COUNT: u64 = 8;

const _: () = {
    assert!(IPA_LIMIT.is_power_of_two());
    assert!(LAYOUT_MAX_VCPUS <= u8::MAX as u32);
    assert!(UART_REG_COUNT <= UART_SIZE);
};

fn compose_cmdline(has_root_disk: bool, root_read_only: bool, extra: &str) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    parts.push("console=hvc0");
    if has_root_disk {
        if root_read_only {
            parts.push("root=/dev/vda ro");
        } else {
            parts.push("root=/dev/vda rw");
        }
    }
    if !extra.is_empty() {
        parts.push(extra);
    }
    parts.join(" ")
}

#[inline]
const fn uart_reg(offset: u64) -> Option<u16> {
    if offset < UART_REG_COUNT {
        Some(offset as u16)
    } else {
        None
    }
}

fn uart_mmio_offset(addr: u64, len: u8) -> Option<u64> {
    let end = addr.checked_add(u64::from(len))?;
    if addr >= UART_BASE && end <= UART_END {
        Some(addr - UART_BASE)
    } else {
        None
    }
}

fn uart_mmio_write(uart: &mut Serial8250, offset: u64, data: &[u8]) -> ([u8; 8], usize) {
    let mut tx = [0u8; 8];
    let mut tx_len = 0usize;
    for (i, &byte) in data.iter().take(tx.len()).enumerate() {
        let Some(reg) = offset.checked_add(i as u64).and_then(uart_reg) else {
            continue;
        };
        if let Some(ch) = uart.write_reg(reg, byte)
            && let Some(dst) = tx.get_mut(tx_len)
        {
            *dst = ch;
            tx_len += 1;
        }
    }
    (tx, tx_len)
}

fn uart_mmio_read(uart: &Serial8250, offset: u64, out: &mut [u8]) {
    for (i, dst) in out.iter_mut().enumerate() {
        *dst = offset
            .checked_add(i as u64)
            .and_then(uart_reg)
            .map_or(0xff, |reg| uart.read_reg(reg));
    }
}

fn handle_uart_mmio(
    shared: &SharedState<Arm64>,
    vcpu_idx: usize,
    offset: u64,
    len: u8,
    write: bool,
    data: &[u8; 8],
) -> Result<(), PlatformError> {
    let access_len = usize::from(len);
    if write {
        let (tx, tx_len) = if let Some(slice) = data.get(..access_len) {
            let mut uart = lock_unpoison(&shared.serial);
            uart_mmio_write(&mut uart, offset, slice)
        } else {
            ([0u8; 8], 0)
        };
        if tx_len > 0
            && let Some(bytes) = tx.get(..tx_len)
        {
            shared.serial_output.push(bytes);
        }
    } else {
        let mut out = [0xffu8; 8];
        if let Some(slice) = out.get_mut(..access_len) {
            let uart = lock_unpoison(&shared.serial);
            uart_mmio_read(&uart, offset, slice);
            drop(uart);
            if let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx) {
                vcpu.complete_read(slice)?;
            }
        }
    }
    Ok(())
}

fn classify_system_exit(exit: VmExit) -> ExitAction {
    match exit {
        VmExit::SystemEvent(SystemEvent::Reset) => ExitAction::End(MachineExit::Reset),
        VmExit::SystemEvent(SystemEvent::Shutdown) => ExitAction::End(MachineExit::PowerOff),
        _ => ExitAction::Unhandled,
    }
}

impl VividArch for Arm64 {
    const MAX_VCPUS: u8 = LAYOUT_MAX_VCPUS as u8;
    const VIRTIO_MMIO_SIZE: u64 = VIRTIO_MMIO_SIZE;
    const DEVICE_MEMORY_END: u64 = IPA_LIMIT;
    const SNAPSHOT_MAGIC: &'static [u8; 8] = crate::snapshot::ARM64_MAGIC;

    fn ram_regions(ram_bytes: u64) -> Result<Vec<(GuestAddress, u64)>, Error> {
        ram_regions(ram_bytes)
    }

    fn vm_config() -> Self::VmConfig {
        Arm64VmConfig {
            ipa_bits: IPA_BITS,
            gic_dist_addr: GIC_DIST_ADDR.raw(),
            gic_redist_addr: GIC_REDIST_ADDR.raw(),
        }
    }

    fn build_kvm(kvm: &Kvm, vcpus: u8) -> Result<KvmMachine<Self>, PlatformError> {
        let vcpu_cfgs = vec![Arm64VcpuConfig; usize::from(vcpus)];
        Arm64::build(kvm, &Self::vm_config(), &vcpu_cfgs)
    }

    fn virtio_mmio_addr(index: u32) -> Option<GuestAddress> {
        virtio_mmio_addr(index)
    }

    fn device_memory_start(ram_bytes: u64) -> Option<GuestAddress> {
        device_memory_start(ram_bytes)
    }

    fn virtio_irq_line(irqchip: &Self::IrqChip, index: u32) -> Option<u32> {
        let spi = virtio_mmio_spi(index)?;
        Arm64::irq_line(irqchip, spi)
    }

    fn load_kernel<R: Read + Seek>(
        mem: &GuestMemory,
        kernel_image: &mut R,
    ) -> Result<LoadedKernel, Error> {
        load_image_kernel(mem, kernel_image, RAM_BASE)
    }

    fn boot(
        machine: &KvmMachine<Self>,
        mem: &GuestMemory,
        kernel: LoadedKernel,
        params: &BootParams<'_>,
    ) -> Result<String, Error> {
        if params.initrd.is_some() {
            return Err(Error::InitrdUnsupported);
        }
        let mut mpidrs = Vec::with_capacity(machine.vcpus.len());
        for vcpu in &machine.vcpus {
            mpidrs.push(Arm64::mpidr(vcpu).map_err(Error::Platform)?);
        }

        let cmdline = compose_cmdline(
            params.has_root_disk,
            params.root_read_only,
            params.extra_cmdline,
        );
        // On arm64, `Arm64::irq_line` returns the GIC SPI number directly (both the `KVM_IRQFD`
        // GSI and the FDT `interrupts` SPI cell), matching `BootConfig::virtio_devices`.
        let entry = write_boot_data(
            mem,
            &BootConfig {
                ram_bytes: params.ram_bytes,
                mpidrs: &mpidrs,
                cmdline: &cmdline,
                kernel,
                virtio_devices: params.mmio_devices,
                serial: true,
            },
        )?;

        let boot_state = Arm64BootState {
            pc: entry.pc,
            x0: entry.x0,
        };
        Arm64::set_boot_state(machine, &boot_state).map_err(Error::Platform)?;
        Ok(cmdline)
    }

    fn handle_exit(
        shared: &SharedState<Self>,
        vcpu_idx: usize,
        exit: VmExit,
    ) -> Result<ExitAction, PlatformError> {
        match exit {
            VmExit::Mmio {
                addr,
                len,
                write,
                data,
            } => {
                let Some(offset) = uart_mmio_offset(addr, len) else {
                    return Ok(ExitAction::Unhandled);
                };
                handle_uart_mmio(shared, vcpu_idx, offset, len, write, &data)?;
                Ok(ExitAction::Continue)
            }
            VmExit::Nisv { .. } => {
                let vcpu = shared
                    .machine
                    .vcpus
                    .get(vcpu_idx)
                    .ok_or(PlatformError::InvalidArgument)?;
                Arm64::inject_external_data_abort(vcpu)?;
                Ok(ExitAction::Continue)
            }
            other => Ok(classify_system_exit(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_cmdline_omits_virtio_mmio_and_reboot_k() {
        assert_eq!(compose_cmdline(false, false, ""), "console=hvc0");
        assert_eq!(
            compose_cmdline(true, false, "vivid.exit=reboot"),
            "console=hvc0 root=/dev/vda rw vivid.exit=reboot"
        );
        assert_eq!(
            compose_cmdline(true, true, ""),
            "console=hvc0 root=/dev/vda ro"
        );
        assert_eq!(
            compose_cmdline(false, true, "init=/sbin/vivid-init"),
            "console=hvc0 init=/sbin/vivid-init"
        );
    }

    #[test]
    fn uart_mmio_offset_and_register_mapping() {
        // Window bounds and straddling/overflow rejection.
        assert_eq!(uart_mmio_offset(UART_BASE - 1, 1), None);
        assert_eq!(uart_mmio_offset(UART_BASE - 1, 2), None);
        assert_eq!(uart_mmio_offset(UART_BASE, 1), Some(0));
        assert_eq!(uart_mmio_offset(UART_BASE + 7, 1), Some(7));
        assert_eq!(uart_mmio_offset(UART_END - 1, 1), Some(UART_SIZE - 1));
        assert_eq!(uart_mmio_offset(UART_END - 1, 2), None);
        assert_eq!(uart_mmio_offset(UART_END, 1), None);
        assert_eq!(uart_mmio_offset(u64::MAX, 1), None);

        for off in 0..UART_REG_COUNT {
            assert_eq!(uart_reg(off), Some(off as u16));
        }
        assert_eq!(uart_reg(UART_REG_COUNT), None);
        assert_eq!(uart_reg(UART_SIZE - 1), None);

        // Single-byte register writes/reads and out-of-register offsets inside the UART page.
        let mut uart = Serial8250::new();
        let (tx, tx_len) = uart_mmio_write(&mut uart, 0, b"A");
        assert_eq!(&tx[..tx_len], b"A");

        let (_tx, tx_len) = uart_mmio_write(&mut uart, 7, &[0x5a]);
        assert_eq!(tx_len, 0);
        let mut buf = [0u8; 1];
        uart_mmio_read(&uart, 7, &mut buf);
        assert_eq!(buf, [0x5a]);

        // Offsets >= 8 inside the UART page read as 0xff and ignore writes.
        let (tx, tx_len) = uart_mmio_write(&mut uart, 8, b"Z");
        assert_eq!(tx_len, 0);
        assert_eq!(&tx[..tx_len], b"");
        let mut out4 = [0u8; 4];
        uart_mmio_read(&uart, 8, &mut out4);
        assert_eq!(out4, [0xff; 4]);

        // Multi-byte access straddling register 7 into non-register offsets.
        let mut straddle = [0u8; 4];
        uart_mmio_read(&uart, 6, &mut straddle);
        assert_eq!(straddle[0], uart.read_reg(6));
        assert_eq!(straddle[1], 0x5a);
        assert_eq!(straddle[2], 0xff);
        assert_eq!(straddle[3], 0xff);

        // Multi-byte write across registers 0..4 (THR, IER, FCR, LCR).
        let (tx, tx_len) = uart_mmio_write(&mut uart, 0, &[b'B', 0x05, 0x01, 0x03]);
        assert_eq!(&tx[..tx_len], b"B");
        let mut regs = [0u8; 4];
        uart_mmio_read(&uart, 0, &mut regs);
        assert_eq!(regs[0], 0x00); // RBR
        assert_eq!(regs[1], 0x05); // IER
        assert_eq!(regs[2] >> 6, 3); // IIR FIFO enabled
        assert_eq!(regs[3], 0x03); // LCR
    }

    #[test]
    fn classify_system_exit_maps_reset_shutdown_and_leaves_fatal_exits_unhandled() {
        assert!(matches!(
            classify_system_exit(VmExit::SystemEvent(SystemEvent::Reset)),
            ExitAction::End(MachineExit::Reset)
        ));
        assert!(matches!(
            classify_system_exit(VmExit::SystemEvent(SystemEvent::Shutdown)),
            ExitAction::End(MachineExit::PowerOff)
        ));
        for fatal in [
            VmExit::SystemEvent(SystemEvent::Crash),
            VmExit::SystemEvent(SystemEvent::Suspend),
            VmExit::Halt,
            VmExit::DirtyRingFull,
            VmExit::FailEntry(1),
            VmExit::InternalError(2),
            VmExit::Unknown(99),
        ] {
            assert!(
                matches!(classify_system_exit(fatal), ExitAction::Unhandled),
                "expected ExitAction::Unhandled for {fatal:?}"
            );
        }
    }

    #[test]
    fn build_rejects_zero_console_capacities() {
        use std::io::Cursor;

        let bad_out = Arm64Machine::build(
            MachineConfig {
                ram_bytes: 64 * 1024 * 1024,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 0,
                    input_capacity: 64,
                    input_queue_size: crate::console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(Vec::<u8>::new()),
        );
        assert!(matches!(bad_out, Err(Error::Device(_))));

        let bad_in = Arm64Machine::build(
            MachineConfig {
                ram_bytes: 64 * 1024 * 1024,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 64,
                    input_capacity: 0,
                    input_queue_size: crate::console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(Vec::<u8>::new()),
        );
        assert!(matches!(bad_in, Err(Error::Device(_))));
    }
}
