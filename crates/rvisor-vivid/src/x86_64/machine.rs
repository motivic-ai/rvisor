//! x86-64 Vivid machine architecture implementation.

use std::io::{Read, Seek, Write};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::kvm::x86_64::{
    X86_64, X86_64BootState, X86_64LongMode, X86_64VcpuConfig, X86_64VmConfig,
};
use rvisor_kernel_platform::{
    Kvm, Machine as KvmMachine, MachineArch, SystemEvent, VmExit, dirty_page_bytes,
};

use crate::console::{Console, ConsoleHandle};
use crate::device::VirtioDevice;
use crate::error::Error;
use crate::loader::{EM_X86_64, LoadedKernel, load_elf_kernel};
use crate::machine::{
    BootParams, BuiltConfig, ExitAction, SharedState, VividArch, build_unbooted, finish_shared,
};
use crate::mem::{GuestAddress, GuestMemory};
use crate::mmio::validate_transport_state_against_regions;
use crate::output::lock_unpoison;
use crate::ram_image::{RamPiece, plan_ram_pieces};
use crate::x86_64::boot::{BootConfig, MAX_VCPUS, virtio_mmio_cmdline, write_boot_data};
use crate::x86_64::layout::{KERNEL_MIN_ADDR, VIRTIO_MMIO_SIZE, ram_regions, virtio_mmio_addr};
use crate::x86_64::snapshot::{
    DecodedSnapshot, DeviceSnapshotState, MachineSnapshotConfig, RootDiskSnapshotConfig,
    check_config_match, decode_snapshot, encode_snapshot,
};

pub use crate::machine::{ConsoleConfig, ExitCounters, FatalExit, MachineConfig, MachineExit};
pub use crate::output::{ConsoleOutput, DEFAULT_OUTPUT_CAPACITY};

/// A validated, loaded x86-64 Vivid machine whose vCPUs have not yet been started.
pub type PreparedMachine = crate::machine::PreparedMachine<X86_64>;

/// A running x86-64 Vivid machine owning its KVM handles, devices, guest memory, and worker
/// threads (vCPU and device threads).
pub type X86_64Machine = crate::machine::Machine<X86_64>;

const SERIAL_PORT_BASE: u16 = 0x3f8;
const SERIAL_PORT_END: u16 = 0x400;
const KBD_CMD_PORT: u16 = 0x64;
const KBD_CMD_RESET: u8 = 0xfe;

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
) -> Result<bool, PlatformError> {
    let access_len = usize::from(size);

    if port == KBD_CMD_PORT {
        if write {
            if size > 0 && data[0] == KBD_CMD_RESET {
                return Ok(true);
            }
            return Ok(false);
        }
        let zeros = [0u8; 4];
        if let Some(slice) = zeros.get(..access_len)
            && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
        {
            vcpu.complete_read(slice)?;
        }
        return Ok(false);
    }

    if (SERIAL_PORT_BASE..SERIAL_PORT_END).contains(&port) {
        if write {
            let mut tx = [0u8; 4];
            let mut tx_len = 0usize;
            {
                let mut uart = lock_unpoison(&shared.serial);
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
                shared.serial_output.push(bytes);
            }
        } else {
            let mut out = [0xffu8; 4];
            {
                let uart = lock_unpoison(&shared.serial);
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
            if let Some(slice) = out.get(..access_len)
                && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
            {
                vcpu.complete_read(slice)?;
            }
        }
        return Ok(false);
    }

    if !write {
        let ones = [0xffu8; 4];
        if let Some(slice) = ones.get(..access_len)
            && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
        {
            vcpu.complete_read(slice)?;
        }
    }
    Ok(false)
}

impl VividArch for X86_64 {
    const MAX_VCPUS: u8 = MAX_VCPUS;
    const VIRTIO_MMIO_SIZE: u64 = VIRTIO_MMIO_SIZE;

    fn ram_regions(ram_bytes: u64) -> Result<Vec<(GuestAddress, u64)>, Error> {
        ram_regions(ram_bytes)
    }

    fn build_kvm(kvm: &Kvm, vcpus: u8) -> Result<KvmMachine<Self>, PlatformError> {
        let vcpu_cfgs = vec![X86_64VcpuConfig; usize::from(vcpus)];
        X86_64::build(kvm, &X86_64VmConfig, &vcpu_cfgs)
    }

    fn virtio_mmio_addr(index: u32) -> Option<GuestAddress> {
        virtio_mmio_addr(index)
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
            } => {
                if handle_pio(shared, vcpu_idx, port, size, write, &data)? {
                    Ok(ExitAction::End(MachineExit::Reset))
                } else {
                    Ok(ExitAction::Continue)
                }
            }
            VmExit::SystemEvent(SystemEvent::Reset) => Ok(ExitAction::End(MachineExit::Reset)),
            _ => Ok(ExitAction::Unhandled),
        }
    }
}

fn snapshot_config_from(config: &MachineConfig) -> MachineSnapshotConfig {
    MachineSnapshotConfig {
        ram_bytes: config.ram_bytes,
        vcpus: config.vcpus,
        console_output_capacity: config.console.output_capacity,
        console_input_capacity: config.console.input_capacity,
        console_input_queue_size: config.console.input_queue_size,
        root_disk: config.root_disk.as_ref().map(|blk| RootDiskSnapshotConfig {
            sectors: blk.capacity_sectors(),
            read_only: blk.is_read_only(),
            queue_size: blk.queue_size(),
        }),
    }
}

fn snapshot_config_from_built(config: &BuiltConfig) -> MachineSnapshotConfig {
    MachineSnapshotConfig {
        ram_bytes: config.ram_bytes,
        vcpus: config.vcpus,
        console_output_capacity: config.console_output_capacity,
        console_input_capacity: config.console_input_capacity,
        console_input_queue_size: config.console_input_queue_size,
        root_disk: config.root_disk.map(|blk| RootDiskSnapshotConfig {
            sectors: blk.sectors,
            read_only: blk.read_only,
            queue_size: blk.queue_size,
        }),
    }
}

struct ValidatedRestore<'a> {
    regions: Vec<(GuestAddress, u64)>,
    console_dev: Console,
    console_handle: ConsoleHandle,
    decoded: DecodedSnapshot<'a>,
    vm_cfg: X86_64VmConfig,
    vcpu_cfgs: Vec<X86_64VcpuConfig>,
}

fn validate_restore_inputs<'a>(
    config: &MachineConfig,
    state: &'a [u8],
) -> Result<ValidatedRestore<'a>, Error> {
    if config.vcpus == 0 || config.vcpus > MAX_VCPUS {
        return Err(Error::InvalidVcpuCount);
    }
    let regions = ram_regions(config.ram_bytes)?;
    let (console_dev, console_handle) = Console::new(
        config.console.output_capacity,
        config.console.input_capacity,
        config.console.input_queue_size,
    )?;
    let target_cfg = snapshot_config_from(config);

    let decoded = decode_snapshot(state)?;
    check_config_match(&decoded.config, &target_cfg)?;

    let (vm_cfg, vcpu_cfgs) =
        X86_64::decode_config(decoded.platform_config).map_err(Error::Platform)?;
    if vcpu_cfgs.len() != usize::from(config.vcpus) {
        return Err(Error::SnapshotConfigMismatch {
            field: "platform_config.vcpus",
        });
    }

    let Some(console_state) = decoded.devices.transports.first() else {
        return Err(Error::SnapshotMalformed("missing console transport state"));
    };
    validate_transport_state_against_regions(
        console_dev.device_type(),
        console_dev.features(),
        console_dev.config_generation(),
        console_dev.queue_max_sizes(),
        console_state,
        &regions,
    )?;
    if let Some(block_dev) = config.root_disk.as_ref() {
        let Some(block_state) = decoded.devices.transports.get(1) else {
            return Err(Error::SnapshotMalformed("missing block transport state"));
        };
        validate_transport_state_against_regions(
            block_dev.device_type(),
            block_dev.features(),
            block_dev.config_generation(),
            block_dev.queue_max_sizes(),
            block_state,
            &regions,
        )?;
    }

    Ok(ValidatedRestore {
        regions,
        console_dev,
        console_handle,
        decoded,
        vm_cfg,
        vcpu_cfgs,
    })
}

fn restore_into_shared(
    shared: &SharedState<X86_64>,
    decoded: &DecodedSnapshot<'_>,
    ram: Option<&mut dyn Read>,
) -> Result<(), Error> {
    if decoded.devices.transports.len() != shared.devices().len() {
        return Err(Error::SnapshotMalformed("virtio transport count mismatch"));
    }

    if let Some(ram) = ram {
        shared.mem().fill_all_from(ram, true)?;
    }
    X86_64::restore(&shared.machine, decoded.isa_state).map_err(Error::Platform)?;
    lock_unpoison(&shared.serial).restore(decoded.devices.serial)?;

    for (dev, state) in shared.devices().iter().zip(&decoded.devices.transports) {
        let active = {
            let mut transport = lock_unpoison(dev.transport());
            transport.restore(state, shared.mem())?;
            transport.is_active()
        };
        // Re-assert pending virtio IRQ after ISA restore in case the irqfd workqueue had not yet
        // latched it into the IOAPIC/LAPIC before pause.
        if state.interrupt_status != 0 {
            dev.signal_irq();
        }
        // Wake the device thread once on start so any available descriptors written before pause
        // are processed even though this machine uses a fresh eventfd.
        if active {
            dev.signal_notify();
        }
    }
    Ok(())
}

impl crate::machine::Machine<X86_64> {
    /// Rebuilds an unbooted x86-64 Vivid machine from `config`, validates `state` against it
    /// before touching any guest state, fills guest RAM from `ram` in ascending guest physical
    /// address order ([`ram_regions`]), restores ISA and device state, and returns a
    /// [`PreparedMachine`] ready to resume execution from the saved point.
    ///
    /// Refuses any configuration mismatch (reporting the differing field) before opening KVM,
    /// allocating RAM, or reading from `ram`. `extra_cmdline` and `output_capacity` need not match
    /// the saved machine.
    pub fn restore(
        config: MachineConfig,
        state: &[u8],
        ram: &mut dyn Read,
    ) -> Result<PreparedMachine, Error> {
        let validated = validate_restore_inputs(&config, state)?;

        let kvm = Kvm::open().map_err(Error::Platform)?;
        let kvm_machine = X86_64::build(&kvm, &validated.vm_cfg, &validated.vcpu_cfgs)
            .map_err(Error::Platform)?;
        let unbooted = build_unbooted(
            config,
            validated.console_dev,
            validated.console_handle,
            &validated.regions,
            kvm_machine,
            None,
        )?;
        let shared = finish_shared(unbooted, String::new());
        restore_into_shared(&shared, &validated.decoded, Some(ram))?;
        Ok(PreparedMachine::from_shared(shared))
    }

    /// Rebuilds an unbooted x86-64 Vivid machine from `config`, validates `state` and `pieces`
    /// before opening KVM or reserving memory, maps each piece privately (`MAP_PRIVATE`) into a
    /// reserved guest RAM region without copying bytes, restores ISA and device state, and returns
    /// a [`PreparedMachine`] ready to resume execution from the saved point.
    ///
    /// Image ranges not covered by any piece read as zero. Guest and monitor writes go to private
    /// pages and never modify any backing file or sibling machine restored from the same files.
    pub fn restore_mapped(
        config: MachineConfig,
        state: &[u8],
        pieces: &[RamPiece<'_>],
    ) -> Result<PreparedMachine, Error> {
        let validated = validate_restore_inputs(&config, state)?;
        let planned = plan_ram_pieces(&validated.regions, pieces, dirty_page_bytes())?;

        let kvm = Kvm::open().map_err(Error::Platform)?;
        let kvm_machine = X86_64::build(&kvm, &validated.vm_cfg, &validated.vcpu_cfgs)
            .map_err(Error::Platform)?;
        let unbooted = build_unbooted(
            config,
            validated.console_dev,
            validated.console_handle,
            &validated.regions,
            kvm_machine,
            Some(&planned),
        )?;
        let shared = finish_shared(unbooted, String::new());
        restore_into_shared(&shared, &validated.decoded, None)?;
        Ok(PreparedMachine::from_shared(shared))
    }

    /// Captures the versioned machine state blob (configuration, platform configuration, ISA
    /// state, 8250 serial registers, and virtio-mmio transport and queue state).
    ///
    /// Refused with [`Error::NotPaused`] unless the machine is currently paused. Checks that no
    /// virtio device has an in-flight chain. Host-side buffers that are not guest state (captured
    /// console/serial output and console input not yet delivered to the guest) are not saved.
    pub fn save_state(&self) -> Result<Vec<u8>, Error> {
        let shared = self.shared();
        if !shared.is_fully_parked() {
            return Err(Error::NotPaused);
        }
        let (vm_cfg, vcpu_cfgs) = &shared.machine.config;
        let mut platform_config = Vec::new();
        X86_64::encode_config(vm_cfg, vcpu_cfgs, &mut platform_config);

        let mut isa_state = Vec::new();
        X86_64::save(&shared.machine, &mut isa_state).map_err(Error::Platform)?;

        let serial = lock_unpoison(&shared.serial).snapshot();
        let mut transports = Vec::with_capacity(shared.devices().len());
        for dev in shared.devices() {
            transports.push(lock_unpoison(dev.transport()).snapshot()?);
        }

        let snapshot_config = snapshot_config_from_built(shared.built_config());
        let devices = DeviceSnapshotState { serial, transports };
        encode_snapshot(&snapshot_config, &platform_config, &isa_state, &devices)
    }

    /// Writes guest RAM to `out` region by region in ascending guest physical address order
    /// ([`ram_regions`]), matching the stream order consumed by [`Self::restore`].
    ///
    /// Refused with [`Error::NotPaused`] unless the machine is currently paused. Host-side buffers
    /// that are not guest state (captured output and undelivered console input) are not included.
    pub fn save_ram(&self, out: &mut dyn Write) -> Result<(), Error> {
        let shared = self.shared();
        if !shared.is_fully_parked() {
            return Err(Error::NotPaused);
        }
        shared.mem().copy_all_to(out)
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
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 0,
                    input_capacity: 64,
                    input_queue_size: DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
            },
            &mut Cursor::new(Vec::<u8>::new()),
        );
        assert!(matches!(bad_out, Err(Error::Device(_))));

        let bad_in = X86_64Machine::build(
            MachineConfig {
                ram_bytes: 32 * 1024 * 1024,
                vcpus: 1,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 64,
                    input_capacity: 0,
                    input_queue_size: DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
            },
            &mut Cursor::new(Vec::<u8>::new()),
        );
        assert!(matches!(bad_in, Err(Error::Device(_))));

        for bad_q in [0u16, 1, 3, 15, 17, 512, u16::MAX] {
            let err = X86_64Machine::build(
                MachineConfig {
                    ram_bytes: 32 * 1024 * 1024,
                    vcpus: 1,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 64,
                        input_capacity: 64,
                        input_queue_size: bad_q,
                    },
                    root_disk: None,
                    output_capacity: 0,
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
}
