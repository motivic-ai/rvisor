//! x86-64 Vivid machine architecture implementation.

use std::io::{Read, Seek};
use std::sync::Mutex;

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::kvm::x86_64::{
    CpuGenTag, X86_64, X86_64BootState, X86_64LongMode, X86_64VcpuConfig, X86_64VmConfig,
};
use rvisor_kernel_platform::{Kvm, Machine as KvmMachine, MachineArch, SystemEvent, VmExit};

use crate::error::Error;
use crate::loader::{EM_X86_64, LoadedKernel, load_elf_kernel};
use crate::machine::{BootParams, ExitAction, SharedState, VividArch};
use crate::mem::{GuestAddress, GuestMemory};
use crate::output::lock_unpoison;
use crate::serial::Serial8250;
use crate::x86_64::boot::{BootConfig, MAX_VCPUS, virtio_mmio_cmdline, write_boot_data};
use crate::x86_64::layout::{
    ACPI_PM1_CNT_LEN, ACPI_PM1_EVT_LEN, ACPI_PM1_SCI_EN, ACPI_PM1_SLP_EN, ACPI_PM1_SLP_TYP_SHIFT,
    ACPI_PM1A_CNT_PORT, ACPI_PM1A_EVT_PORT, ACPI_SLP_TYP_S5, KBD_CMD_PORT, KBD_CMD_RESET,
    KERNEL_MIN_ADDR, VIRTIO_MMIO_SIZE, device_memory_start, ram_regions, virtio_mmio_addr,
};

pub use crate::machine::{
    AgentChannelConfig, ConsoleConfig, ExitCounters, ExtraDevices, FatalExit, LazyMapped,
    MachineConfig, MachineExit, Mapped, MappedMemory, MappedPrepare, MappedResolver, MappedSink,
};
pub use crate::output::{ConsoleOutput, DEFAULT_OUTPUT_CAPACITY};

/// A validated, loaded x86-64 Vivid machine whose vCPUs have not yet been started.
pub type PreparedMachine = crate::machine::PreparedMachine<X86_64>;

/// A running x86-64 Vivid machine owning its KVM handles, devices, guest memory, and worker
/// threads (vCPU and device threads).
pub type X86_64Machine = crate::machine::Machine<X86_64>;

const SERIAL_PORT_BASE: u16 = 0x3f8;
const SERIAL_PORT_END: u16 = 0x400;

#[derive(Debug, Eq, PartialEq)]
enum PioAction {
    Continue,
    Reset,
    PowerOff,
}

fn compose_cmdline(
    has_root_disk: bool,
    root_read_only: bool,
    mmio_devices: &[(u64, u32)],
    extra: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(String::from("console=hvc0"));
    if has_root_disk {
        if root_read_only {
            parts.push(String::from("root=/dev/vda ro"));
        } else {
            parts.push(String::from("root=/dev/vda rw"));
        }
    }
    parts.push(String::from("reboot=k"));
    let mmio_arg = virtio_mmio_cmdline(mmio_devices);
    if !mmio_arg.is_empty() {
        parts.push(mmio_arg);
    }
    if !extra.is_empty() {
        parts.push(String::from(extra));
    }
    parts.join(" ")
}

fn handle_pio(
    shared: &SharedState<X86_64>,
    vcpu_idx: usize,
    port: u16,
    size: u8,
    write: bool,
    data: &[u8; 4],
) -> Result<PioAction, PlatformError> {
    handle_pio_inner(
        &shared.serial,
        &shared.serial_output,
        port,
        size,
        write,
        data,
        |slice| {
            if let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx) {
                vcpu.complete_read(slice)?;
            }
            Ok(())
        },
    )
}

fn handle_pio_inner<F>(
    serial: &Mutex<Serial8250>,
    serial_output: &ConsoleOutput,
    port: u16,
    size: u8,
    write: bool,
    data: &[u8; 4],
    mut complete_read: F,
) -> Result<PioAction, PlatformError>
where
    F: FnMut(&[u8]) -> Result<(), PlatformError>,
{
    let access_len = usize::from(size);

    if port == KBD_CMD_PORT {
        if write {
            if size > 0 && data[0] == KBD_CMD_RESET {
                return Ok(PioAction::Reset);
            }
            return Ok(PioAction::Continue);
        }
        let zeros = [0u8; 4];
        if let Some(slice) = zeros.get(..access_len) {
            complete_read(slice)?;
        }
        return Ok(PioAction::Continue);
    }

    if (ACPI_PM1A_EVT_PORT..ACPI_PM1A_EVT_PORT + u16::from(ACPI_PM1_EVT_LEN)).contains(&port) {
        if !write {
            let zeros = [0u8; 4];
            if let Some(slice) = zeros.get(..access_len) {
                complete_read(slice)?;
            }
        }
        return Ok(PioAction::Continue);
    }

    if (ACPI_PM1A_CNT_PORT..ACPI_PM1A_CNT_PORT + u16::from(ACPI_PM1_CNT_LEN)).contains(&port) {
        if write {
            if port == ACPI_PM1A_CNT_PORT && size >= 2 {
                let val = u16::from_le_bytes([data[0], data[1]]);
                if (val & ACPI_PM1_SLP_EN) != 0
                    && ((val >> ACPI_PM1_SLP_TYP_SHIFT) & 0x07) == u16::from(ACPI_SLP_TYP_S5)
                {
                    return Ok(PioAction::PowerOff);
                }
            }
            return Ok(PioAction::Continue);
        }
        let mut resp = [0u8; 4];
        if port == ACPI_PM1A_CNT_PORT {
            let sci = ACPI_PM1_SCI_EN.to_le_bytes();
            resp[0] = sci[0];
            resp[1] = sci[1];
        }
        if let Some(slice) = resp.get(..access_len) {
            complete_read(slice)?;
        }
        return Ok(PioAction::Continue);
    }

    if (SERIAL_PORT_BASE..SERIAL_PORT_END).contains(&port) {
        if write {
            let mut tx = [0u8; 4];
            let mut tx_len = 0usize;
            {
                let mut uart = lock_unpoison(serial);
                for (i, &byte) in data.iter().take(access_len).enumerate() {
                    let Some(p) = port.checked_add(i as u16) else {
                        break;
                    };
                    if p >= SERIAL_PORT_END {
                        break;
                    }
                    if let Some(ch) = uart.write_reg(p - SERIAL_PORT_BASE, byte)
                        && let Some(dst) = tx.get_mut(tx_len)
                    {
                        *dst = ch;
                        tx_len += 1;
                    }
                }
            }
            if tx_len > 0
                && let Some(bytes) = tx.get(..tx_len)
            {
                serial_output.push(bytes);
            }
        } else {
            let mut out = [0xffu8; 4];
            {
                let uart = lock_unpoison(serial);
                for (i, dst) in out.iter_mut().take(access_len).enumerate() {
                    let Some(p) = port.checked_add(i as u16) else {
                        break;
                    };
                    if p >= SERIAL_PORT_END {
                        break;
                    }
                    *dst = uart.read_reg(p - SERIAL_PORT_BASE);
                }
            }
            if let Some(slice) = out.get(..access_len) {
                complete_read(slice)?;
            }
        }
        return Ok(PioAction::Continue);
    }

    if !write {
        let ones = [0xffu8; 4];
        if let Some(slice) = ones.get(..access_len) {
            complete_read(slice)?;
        }
    }
    Ok(PioAction::Continue)
}

impl VividArch for X86_64 {
    const MAX_VCPUS: u8 = MAX_VCPUS;
    const VIRTIO_MMIO_SIZE: u64 = VIRTIO_MMIO_SIZE;
    const SNAPSHOT_MAGIC: &'static [u8; 8] = crate::snapshot::X86_64_MAGIC;

    fn physical_address_end(view: &[u8]) -> Result<u64, Error> {
        let bits = Self::gpa_bits(view).map_err(Error::Platform)?;
        1u64.checked_shl(u32::from(bits))
            .ok_or(Error::Platform(PlatformError::InvalidArgument))
    }

    fn restore_accesses(
        config: &(Self::VmConfig, Vec<Self::VcpuConfig>),
        view: &[u8],
        state: &[u8],
    ) -> Result<Vec<(u64, u64)>, PlatformError> {
        X86_64::restore_guest_ranges(config, view, state)
    }

    fn ram_regions(ram_bytes: u64) -> Result<Vec<(GuestAddress, u64)>, Error> {
        ram_regions(ram_bytes)
    }

    fn vm_config(cpu_tag: Option<&str>) -> Result<Self::VmConfig, PlatformError> {
        let cpu_tag = match cpu_tag {
            None => None,
            Some(raw) => Some(CpuGenTag::parse(raw).ok_or(PlatformError::InvalidArgument)?),
        };
        Ok(X86_64VmConfig { cpu_tag })
    }

    fn build_kvm(
        kvm: &Kvm,
        vcpus: u8,
        vm_cfg: &Self::VmConfig,
    ) -> Result<KvmMachine<Self>, PlatformError> {
        let vcpu_cfgs = vec![X86_64VcpuConfig; usize::from(vcpus)];
        X86_64::build(kvm, vm_cfg, &vcpu_cfgs)
    }

    fn probe_cpu_tags(kvm: &Kvm) -> Result<Vec<&'static str>, PlatformError> {
        Ok(X86_64::probe_supported_cpu_tags(kvm)?
            .into_iter()
            .map(CpuGenTag::as_str)
            .collect())
    }

    fn virtio_mmio_addr(index: u32) -> Option<GuestAddress> {
        virtio_mmio_addr(index)
    }

    fn device_memory_start(ram_bytes: u64) -> Option<GuestAddress> {
        device_memory_start(ram_bytes)
    }

    fn virtio_irq_line(irqchip: &Self::IrqChip, index: u32) -> Option<u32> {
        X86_64::irq_line(irqchip, index)
    }

    fn load_kernel<R: Read + Seek>(
        mem: &GuestMemory,
        kernel_image: &mut R,
    ) -> Result<LoadedKernel, Error> {
        load_elf_kernel(mem, kernel_image, KERNEL_MIN_ADDR, EM_X86_64)
    }

    fn boot(
        machine: &KvmMachine<Self>,
        mem: &GuestMemory,
        kernel: LoadedKernel,
        params: &BootParams<'_>,
    ) -> Result<String, Error> {
        let cmdline = compose_cmdline(
            params.has_root_disk,
            params.root_read_only,
            params.mmio_devices,
            params.extra_cmdline,
        );
        let entry = write_boot_data(
            mem,
            &BootConfig {
                ram_bytes: params.ram_bytes,
                vcpus: params.vcpus,
                initrd: params.initrd,
                cmdline: &cmdline,
                kernel,
            },
        )?;

        let boot_state = X86_64BootState {
            rip: entry.rip,
            rsi: entry.rsi,
            long_mode: Some(X86_64LongMode {
                cr3: entry.cr3,
                gdt_base: entry.gdt_base,
                gdt_limit: entry.gdt_limit,
                rsp: entry.rsp,
            }),
        };
        X86_64::set_boot_state(machine, &boot_state).map_err(Error::Platform)?;
        Ok(cmdline)
    }

    fn handle_exit(
        shared: &SharedState<Self>,
        vcpu_idx: usize,
        exit: VmExit,
    ) -> Result<ExitAction, PlatformError> {
        match exit {
            VmExit::Pio {
                port,
                size,
                write,
                data,
            } => match handle_pio(shared, vcpu_idx, port, size, write, &data)? {
                PioAction::Continue => Ok(ExitAction::Continue),
                PioAction::Reset => Ok(ExitAction::End(MachineExit::Reset)),
                PioAction::PowerOff => Ok(ExitAction::End(MachineExit::PowerOff)),
            },
            VmExit::SystemEvent(SystemEvent::Reset) => Ok(ExitAction::End(MachineExit::Reset)),
            VmExit::SystemEvent(SystemEvent::Shutdown) => {
                Ok(ExitAction::End(MachineExit::PowerOff))
            }
            _ => Ok(ExitAction::Unhandled),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_cmdline_orders_machine_args_before_extra() {
        assert_eq!(
            compose_cmdline(false, false, &[(0xd000_0000, 5)], ""),
            "console=hvc0 reboot=k virtio_mmio.device=4K@0xd0000000:5"
        );
        assert_eq!(
            compose_cmdline(
                true,
                false,
                &[(0xd000_0000, 5), (0xd000_1000, 6)],
                "vivid.exit=reboot"
            ),
            "console=hvc0 root=/dev/vda rw reboot=k \
             virtio_mmio.device=4K@0xd0000000:5 virtio_mmio.device=4K@0xd0001000:6 \
             vivid.exit=reboot"
        );
        assert_eq!(
            compose_cmdline(true, true, &[(0xd000_0000, 5), (0xd000_1000, 6)], ""),
            "console=hvc0 root=/dev/vda ro reboot=k \
             virtio_mmio.device=4K@0xd0000000:5 virtio_mmio.device=4K@0xd0001000:6"
        );
    }

    #[test]
    fn build_rejects_invalid_console_config() {
        use std::io::Cursor;

        use crate::console::DEFAULT_INPUT_QUEUE_SIZE;

        let bad_out = X86_64Machine::build(
            MachineConfig {
                ram_bytes: 32 * 1024 * 1024,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 0,
                    input_capacity: 64,
                    input_queue_size: DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(Vec::<u8>::new()),
        );
        assert!(matches!(bad_out, Err(Error::Device(_))));

        let bad_in = X86_64Machine::build(
            MachineConfig {
                ram_bytes: 32 * 1024 * 1024,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 64,
                    input_capacity: 0,
                    input_queue_size: DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(Vec::<u8>::new()),
        );
        assert!(matches!(bad_in, Err(Error::Device(_))));

        for bad_q in [0u16, 1, 3, 15, 17, 512, u16::MAX] {
            let err = X86_64Machine::build(
                MachineConfig {
                    ram_bytes: 32 * 1024 * 1024,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 64,
                        input_capacity: 64,
                        input_queue_size: bad_q,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(Vec::<u8>::new()),
            )
            .err()
            .expect("invalid input_queue_size must fail build");
            assert!(matches!(err, Error::Device(_)));
            assert!(
                err.to_string().contains("input_queue_size"),
                "error for {bad_q} must name input_queue_size, got: {err}"
            );
        }
    }

    #[test]
    fn handle_pio_kbd_reset_acpi_pm1_serial_and_unknown_port() {
        let serial = Mutex::new(Serial8250::new());
        let output = ConsoleOutput::new(256);
        let pio = |port: u16, size: u8, is_write: bool, data: &[u8; 4]| {
            let mut read_buf = Vec::new();
            let res = handle_pio_inner(&serial, &output, port, size, is_write, data, |s| {
                read_buf.extend_from_slice(s);
                Ok(())
            });
            (res, read_buf)
        };

        // i8042 reset and non-reset writes / read.
        assert_eq!(
            pio(KBD_CMD_PORT, 1, true, &[KBD_CMD_RESET, 0, 0, 0]).0,
            Ok(PioAction::Reset)
        );
        assert_eq!(
            pio(KBD_CMD_PORT, 1, true, &[0x00, 0, 0, 0]).0,
            Ok(PioAction::Continue)
        );
        let (res, read_buf) = pio(KBD_CMD_PORT, 1, false, &[0; 4]);
        assert_eq!(res, Ok(PioAction::Continue));
        assert_eq!(read_buf, [0]);

        // ACPI PM1a_CNT read reports SCI_EN; S5 + SLP_EN triggers PowerOff.
        let (res, read_buf) = pio(ACPI_PM1A_CNT_PORT, 2, false, &[0; 4]);
        assert_eq!(res, Ok(PioAction::Continue));
        assert_eq!(read_buf, ACPI_PM1_SCI_EN.to_le_bytes());

        let s5 = (ACPI_PM1_SLP_EN | (u16::from(ACPI_SLP_TYP_S5) << ACPI_PM1_SLP_TYP_SHIFT))
            .to_le_bytes();
        assert_eq!(
            pio(ACPI_PM1A_CNT_PORT, 2, true, &[s5[0], s5[1], 0, 0]).0,
            Ok(PioAction::PowerOff)
        );
        let no_slp_en = (u16::from(ACPI_SLP_TYP_S5) << ACPI_PM1_SLP_TYP_SHIFT).to_le_bytes();
        assert_eq!(
            pio(
                ACPI_PM1A_CNT_PORT,
                2,
                true,
                &[no_slp_en[0], no_slp_en[1], 0, 0]
            )
            .0,
            Ok(PioAction::Continue)
        );

        // ACPI PM1a_EVT read returns zeros.
        let (res, read_buf) = pio(ACPI_PM1A_EVT_PORT, 2, false, &[0; 4]);
        assert_eq!(res, Ok(PioAction::Continue));
        assert_eq!(read_buf, [0, 0]);

        // 8250 multi-byte write (THR='A', IER=0x03) and multi-byte read across LCR/MCR/LSR/MSR.
        assert_eq!(
            pio(SERIAL_PORT_BASE, 2, true, &[b'A', 0x03, 0, 0]).0,
            Ok(PioAction::Continue)
        );
        assert_eq!(output.snapshot(), b"A");
        let (res, read_buf) = pio(SERIAL_PORT_BASE, 2, false, &[0; 4]);
        assert_eq!(res, Ok(PioAction::Continue));
        assert_eq!(read_buf[1], 0x03);

        // Unknown port read returns all 0xff bytes.
        let (res, read_buf) = pio(0x0080, 4, false, &[0; 4]);
        assert_eq!(res, Ok(PioAction::Continue));
        assert_eq!(read_buf, [0xff, 0xff, 0xff, 0xff]);
    }
}
