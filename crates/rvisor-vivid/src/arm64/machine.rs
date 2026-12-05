//! arm64 Vivid machine architecture implementation.

use std::io::{Read, Seek};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::kvm::arm64::{
    Arm64, Arm64BootState, Arm64CpuTag, Arm64VcpuConfig, Arm64VmConfig,
};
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

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum UartMmioResult {
    Write { tx: [u8; 8], len: usize },
    Read { data: [u8; 8], len: usize },
}

fn uart_mmio_dispatch(
    uart: &mut Serial8250,
    offset: u64,
    len: u8,
    write: bool,
    data: &[u8; 8],
) -> Result<UartMmioResult, PlatformError> {
    let access_len = usize::from(len);
    if write {
        let slice = data
            .get(..access_len)
            .ok_or(PlatformError::InvalidArgument)?;
        let (tx, tx_len) = uart_mmio_write(uart, offset, slice);
        Ok(UartMmioResult::Write { tx, len: tx_len })
    } else {
        let mut out = [0xffu8; 8];
        let slice = out
            .get_mut(..access_len)
            .ok_or(PlatformError::InvalidArgument)?;
        uart_mmio_read(uart, offset, slice);
        Ok(UartMmioResult::Read {
            data: out,
            len: access_len,
        })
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
    let result = {
        let mut uart = lock_unpoison(&shared.serial);
        uart_mmio_dispatch(&mut uart, offset, len, write, data)?
    };
    match result {
        UartMmioResult::Write { tx, len } => {
            if len > 0
                && let Some(bytes) = tx.get(..len)
            {
                shared.serial_output.push(bytes);
            }
        }
        UartMmioResult::Read { data, len } => {
            if let Some(slice) = data.get(..len)
                && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
            {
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
    const LAYOUT_END: u64 = IPA_LIMIT;
    const SNAPSHOT_MAGIC: &'static [u8; 8] = crate::snapshot::ARM64_MAGIC;

    fn ram_regions(ram_bytes: u64) -> Result<Vec<(GuestAddress, u64)>, Error> {
        ram_regions(ram_bytes)
    }

    fn vm_config(cpu_tag: Option<&str>) -> Result<Self::VmConfig, PlatformError> {
        let parsed = match cpu_tag {
            Some(tag) => Some(Arm64CpuTag::parse(tag).ok_or(PlatformError::InvalidArgument)?),
            None => None,
        };
        Ok(Arm64VmConfig {
            ipa_bits: IPA_BITS,
            gic_dist_addr: GIC_DIST_ADDR.raw(),
            gic_redist_addr: GIC_REDIST_ADDR.raw(),
            cpu_tag: parsed,
        })
    }

    fn probe_cpu_tags(kvm: &Kvm) -> Result<Vec<&'static str>, PlatformError> {
        Ok(Arm64::probe_cpu_tags(kvm)?
            .into_iter()
            .map(Arm64CpuTag::as_str)
            .collect())
    }

    fn build_kvm(
        kvm: &Kvm,
        vcpus: u8,
        vm_cfg: &Self::VmConfig,
    ) -> Result<KvmMachine<Self>, PlatformError> {
        let vcpu_cfgs = vec![Arm64VcpuConfig; usize::from(vcpus)];
        Arm64::build(kvm, vm_cfg, &vcpu_cfgs)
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
                initrd: params.initrd,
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
#[path = "machine_tests.rs"]
mod tests;
