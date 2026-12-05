//! Architecture trait (`VividArch`) and machine construction helpers.

use core::sync::atomic::AtomicU64;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{
    BackingRegistry, EventFd, GuestRam, Kvm, LinuxHost, Machine as KvmMachine, MachineArch,
};

use crate::agent_channel::AgentChannel;
use crate::block::{Block, BlockBackend, VIRTIO_BLK_F_RO};
use crate::console::{Console, ConsoleHandle};
use crate::device::VirtioDevice;
use crate::error::Error;
use crate::mem::{GuestAddress, GuestMemory};
use crate::mmio::{MmioTransport, REG_QUEUE_NOTIFY};
use crate::net::{Net, NetBackend};
use crate::output::{ConsoleOutput, DEFAULT_OUTPUT_CAPACITY, lock_unpoison};
use crate::pmem::Pmem;
use crate::ram_image::{RegionPiece, WatchedImage};
use crate::serial::Serial8250;
use crate::snapshot::{DiskSnapshotConfig, MachineSnapshotConfig, NetSnapshotConfig};

use super::lifecycle::{IrqFdInterrupt, MmioDeviceSlot, RunControl};
use super::mapped::{LazyDevice, LazyMapped, Mapped, MappedMemory, place_mapped, watched_ranges};
use super::{MachineConfig, MachineExit};

pub(super) mod private {
    use core::sync::atomic::AtomicU64;
    use std::io::{Read, Seek};
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::{Kicker, Kvm, Machine as KvmMachine, MachineArch, VmExit};

    use crate::error::Error;
    use crate::loader::LoadedKernel;
    use crate::mem::{GuestAddress, GuestMemory};
    use crate::output::ConsoleOutput;
    use crate::ram_image::WatchedImage;
    use crate::serial::Serial8250;
    use crate::snapshot::MachineSnapshotConfig;

    use super::super::MachineExit;
    use super::super::lifecycle::{MmioDeviceSlot, RunControl};
    use super::super::mapped::LazyDevice;

    pub struct SharedState<A: MachineArch> {
        pub(in crate::machine) cmdline: String,
        pub(in crate::machine) built_config: MachineSnapshotConfig,
        pub(in crate::machine) control: RunControl,
        pub(in crate::machine) mmio_exits: AtomicU64,
        pub(in crate::machine) queue_notify_exits: AtomicU64,
        pub(in crate::machine) console_output: ConsoleOutput,
        pub serial_output: ConsoleOutput,
        pub serial: Mutex<Serial8250>,
        pub(in crate::machine) agent_channel_peer: Mutex<Option<UnixStream>>,
        pub(in crate::machine) devices: Vec<MmioDeviceSlot>,
        // `kickers` precedes `machine` so kickers drop their `RunPage` references before `machine`.
        pub(in crate::machine) kickers: Vec<Kicker>,
        pub machine: KvmMachine<A>,
        /// One entry per mapped device: a [`Mapped::Lazy`] one's handle and watch. After
        /// `machine`, so no vCPU can wait on a page when the watches end, and before `mem`,
        /// so they end while the memory they watch is still mapped.
        pub(in crate::machine) lazy_mapped: Vec<Option<LazyDevice>>,
        // Dropped after `machine` (and after vCPU/device threads join) and before `mem`. Its
        // own drop closes the `RamImage` handle before the watches end.
        pub(in crate::machine) _missing_watches: Option<WatchedImage>,
        pub(in crate::machine) mem: GuestMemory,
    }

    pub struct BootParams<'a> {
        pub ram_bytes: u64,
        pub vcpus: u8,
        pub has_root_disk: bool,
        pub root_read_only: bool,
        pub mmio_devices: &'a [(u64, u32)],
        pub initrd: Option<&'a [u8]>,
        pub extra_cmdline: &'a str,
    }

    pub enum ExitAction {
        Continue,
        End(MachineExit),
        Unhandled,
    }

    pub trait VividArch:
        MachineArch<
            IrqChip: Send + Sync + 'static,
            VmConfig: Send + Sync + 'static,
            VcpuConfig: Send + Sync + 'static,
        > + Sized
        + 'static
    {
        const MAX_VCPUS: u8;
        const VIRTIO_MMIO_SIZE: u64;
        /// Upper bound known from the layout alone, before decoding a saved machine view.
        const LAYOUT_END: u64 = u64::MAX;
        const SNAPSHOT_MAGIC: &'static [u8; 8];

        /// Exclusive end of the guest physical addresses of a built or saved machine view.
        fn physical_address_end(_view: &[u8]) -> Result<u64, Error> {
            Ok(Self::LAYOUT_END)
        }

        /// Guest physical `(address, len)` ranges KVM may access while a saved ISA state is set.
        fn restore_accesses(
            _config: &(Self::VmConfig, Vec<Self::VcpuConfig>),
            _view: &[u8],
            _state: &[u8],
        ) -> Result<Vec<(u64, u64)>, PlatformError> {
            Err(PlatformError::Unsupported)
        }

        fn ram_regions(ram_bytes: u64) -> Result<Vec<(GuestAddress, u64)>, Error>;

        /// Returns the VM-wide KVM configuration for `cpu_tag` that Vivid builds and expects on restore.
        fn vm_config(cpu_tag: Option<&str>) -> Result<Self::VmConfig, PlatformError>;

        fn build_kvm(
            kvm: &Kvm,
            vcpus: u8,
            vm_cfg: &Self::VmConfig,
        ) -> Result<KvmMachine<Self>, PlatformError>;

        /// Returns all curated CPU generation tag names strictly supported by `kvm` on this host.
        fn probe_cpu_tags(_kvm: &Kvm) -> Result<Vec<&'static str>, PlatformError> {
            Ok(Vec::new())
        }

        fn virtio_mmio_addr(index: u32) -> Option<GuestAddress>;

        /// Where guest physical memory that is not RAM starts on a machine with `ram_bytes` of
        /// RAM, or `None` if the architecture has no place for it.
        fn device_memory_start(ram_bytes: u64) -> Option<GuestAddress>;

        fn virtio_irq_line(irqchip: &Self::IrqChip, index: u32) -> Option<u32>;

        fn load_kernel<R: Read + Seek>(
            mem: &GuestMemory,
            kernel_image: &mut R,
        ) -> Result<LoadedKernel, Error>;

        fn boot(
            machine: &KvmMachine<Self>,
            mem: &GuestMemory,
            kernel: LoadedKernel,
            params: &BootParams<'_>,
        ) -> Result<String, Error>;

        fn handle_exit(
            shared: &SharedState<Self>,
            vcpu_idx: usize,
            exit: VmExit,
        ) -> Result<ExitAction, PlatformError>;
    }
}

pub(crate) use private::{BootParams, ExitAction, SharedState, VividArch};

impl<A: MachineArch> SharedState<A> {
    pub(super) fn request_end(&self, outcome: MachineExit) {
        if self.control.request_end(outcome) {
            for kicker in &self.kickers {
                kicker.kick();
            }
            for dev in &self.devices {
                if let Some(sock) = &dev.agent_socket {
                    sock.shutdown();
                }
                let _ = dev.notify.signal();
            }
            let _ = lock_unpoison(&self.agent_channel_peer).take();
            self.console_output.notify_closed();
            self.serial_output.notify_closed();
        }
    }
}

fn net_snapshot_config(net: &Net<Box<dyn NetBackend>>) -> NetSnapshotConfig {
    let cfg = net.config();
    NetSnapshotConfig {
        mac: cfg.mac,
        mtu: cfg.mtu,
        queue_size: cfg.queue_size,
    }
}

fn disk_snapshot_config(blk: &Block<Box<dyn BlockBackend>>) -> DiskSnapshotConfig {
    DiskSnapshotConfig {
        sectors: blk.capacity_sectors(),
        read_only: blk.is_read_only(),
        queue_size: blk.queue_size(),
    }
}

pub(super) fn snapshot_config_from(
    config: &MachineConfig,
    mapped: Vec<u64>,
) -> MachineSnapshotConfig {
    MachineSnapshotConfig {
        ram_bytes: config.ram_bytes,
        vcpus: config.vcpus,
        console_output_capacity: config.console.output_capacity,
        console_input_capacity: config.console.input_capacity,
        console_input_queue_size: config.console.input_queue_size,
        root_disk: config.root_disk.as_ref().map(disk_snapshot_config),
        agent_channel: config.agent_channel,
        extra_disks: config
            .extra
            .disks
            .iter()
            .map(disk_snapshot_config)
            .collect(),
        mapped,
        net: config.extra.net.as_ref().map(net_snapshot_config),
    }
}

pub(crate) struct UnbootedMachine<A: VividArch> {
    pub(super) built_config: MachineSnapshotConfig,
    pub(super) output_cap: usize,
    pub(super) agent_channel_peer: Option<UnixStream>,
    pub(super) devices: Vec<MmioDeviceSlot>,
    pub(super) machine: KvmMachine<A>,
    pub(super) lazy_mapped: Vec<Option<LazyDevice>>,
    pub(super) mem: GuestMemory,
    pub(super) mmio_specs: Vec<(u64, u32)>,
    pub(super) has_root_disk: bool,
    pub(super) root_read_only: bool,
}

impl<A: VividArch> UnbootedMachine<A> {
    pub(crate) fn view_digest(&self) -> [u8; 32] {
        crate::snapshot::view_digest(A::SNAPSHOT_MAGIC, A::machine_view(&self.machine))
    }

    pub(crate) fn new(config: MachineConfig) -> Result<Self, Error> {
        if config.vcpus == 0 || config.vcpus > A::MAX_VCPUS {
            return Err(Error::InvalidVcpuCount);
        }
        let regions = A::ram_regions(config.ram_bytes)?;
        let (console_dev, console_handle) = Console::new(
            config.console.output_capacity,
            config.console.input_capacity,
            config.console.input_queue_size,
        )?;
        let agent_channel = config
            .agent_channel
            .map(|ac| AgentChannel::pair(ac.input_queue_size))
            .transpose()?;

        let vm_cfg = A::vm_config(config.extra.cpu_tag.as_deref()).map_err(Error::Platform)?;
        let kvm = Kvm::open().map_err(Error::Platform)?;
        let machine = A::build_kvm(&kvm, config.vcpus, &vm_cfg).map_err(Error::Platform)?;
        build_unbooted(
            config,
            console_dev,
            console_handle,
            agent_channel,
            &regions,
            machine,
            None,
        )
    }
}

pub(super) fn build_unbooted<A: VividArch>(
    config: MachineConfig,
    console_dev: Console,
    console_handle: ConsoleHandle,
    agent_channel: Option<(AgentChannel, UnixStream)>,
    regions: &[(GuestAddress, u64)],
    machine: KvmMachine<A>,
    mapped_pieces: Option<&[RegionPiece<'_>]>,
) -> Result<UnbootedMachine<A>, Error> {
    let limit = physical_address_end::<A>(A::machine_view(&machine), config.ram_bytes, regions)?;
    let placed = place_mapped::<A>(config.ram_bytes, &config.extra.mapped, limit)?;
    let built_config = snapshot_config_from(&config, placed.iter().map(|&(_, len)| len).collect());

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let mut mem_regions = Vec::with_capacity(regions.len());
    for (slot_idx, &(base, len)) in regions.iter().enumerate() {
        let slot = u32::try_from(slot_idx).map_err(|_| Error::RamSizeOverflow {
            bytes: config.ram_bytes,
        })?;
        let ram = match mapped_pieces {
            None => {
                let len_usize = usize::try_from(len).map_err(|_| Error::RamSizeOverflow {
                    bytes: config.ram_bytes,
                })?;
                let region = host.alloc_backing(len_usize).map_err(Error::Host)?;
                let ram_res = GuestRam::map(&registry, region.id);
                let _ = host.release_region(region.id);
                ram_res.map_err(Error::Platform)?
            }
            Some(pieces) => {
                let ram = GuestRam::reserve(len).map_err(Error::Platform)?;
                for piece in pieces.iter().filter(|p| p.region_index == slot_idx) {
                    ram.map_piece(
                        piece.region_offset,
                        piece.file,
                        piece.file_offset,
                        piece.len,
                    )
                    .map_err(Error::Platform)?;
                }
                ram
            }
        };
        let ram = Arc::new(ram);
        machine
            .vm
            .set_ram(slot, base.raw(), &ram, false)
            .map_err(Error::Platform)?;
        mem_regions.push((base, ram));
    }

    let mut mem = GuestMemory::new(mem_regions)?;

    let mut devices = Vec::with_capacity(3);
    let mut mmio_specs: Vec<(u64, u32)> = Vec::with_capacity(3);

    // Device slot order is fixed: console (`hvc0`), optional root disk (`vda`), optional agent
    // channel (`hvc1`), extra disks, mapped devices, then optional net (`eth0`).
    let console_slot = attach_device(
        &machine,
        &mut devices,
        &mut mmio_specs,
        Box::new(console_dev),
        &CONSOLE_ERRORS,
    )?;
    console_slot.console_handle = Some(console_handle);

    let (has_root_disk, root_read_only) = if let Some(block_dev) = config.root_disk {
        let ro = (block_dev.features() & VIRTIO_BLK_F_RO) != 0;
        attach_device(
            &machine,
            &mut devices,
            &mut mmio_specs,
            Box::new(block_dev),
            &ROOT_DISK_ERRORS,
        )?;
        (true, ro)
    } else {
        (false, false)
    };

    let agent_channel_peer = if let Some((agent_dev, peer)) = agent_channel {
        let agent_socket = agent_dev.socket();
        let agent_slot = attach_device(
            &machine,
            &mut devices,
            &mut mmio_specs,
            Box::new(agent_dev),
            &AGENT_CHANNEL_ERRORS,
        )?;
        agent_slot.agent_socket = Some(agent_socket);
        Some(peer)
    } else {
        None
    };

    for disk in config.extra.disks {
        attach_device(
            &machine,
            &mut devices,
            &mut mmio_specs,
            Box::new(disk),
            &EXTRA_DISK_ERRORS,
        )?;
    }

    let mut lazy_mapped = Vec::new();
    for (index, (mapped, (start, len))) in config.extra.mapped.into_iter().zip(placed).enumerate() {
        let ram = Arc::new(GuestRam::reserve(len).map_err(Error::Platform)?);
        lazy_mapped.push(match mapped {
            Mapped::File(file) => {
                ram.map_piece(0, file.as_fd(), 0, len)
                    .map_err(Error::Platform)?;
                None
            }
            Mapped::Lazy(LazyMapped {
                missing,
                prepare,
                mut resolve,
                ..
            }) => {
                let ranges = watched_ranges(len, missing.as_deref())?;
                let watched = ranges.iter().map(|&(at, len)| (at, at + len)).collect();
                let memory = MappedMemory::new(&ram, watched);
                // Dropped on every way out of here, which closes the handle.
                let mut device = LazyDevice {
                    memory: memory.clone(),
                    _watch: None,
                };
                if let Some(prepare) = prepare {
                    prepare(&memory).map_err(Error::Platform)?;
                }
                if !ranges.is_empty() {
                    let watch = ram
                        .watch_missing(&ranges, move |offset, len| resolve(&memory, offset, len))
                        .map_err(Error::Platform)?;
                    device._watch = Some(watch);
                }
                device.memory.start_watching();
                Some(device)
            }
        });
        let ram_slot = u32::try_from(regions.len() + index)
            .map_err(|_| Error::Device("mapped file memory slot overflow"))?;
        machine
            .vm
            .set_ram(ram_slot, start.raw(), &ram, false)
            .map_err(Error::Platform)?;
        mem.add_device_region(start, ram)?;
        attach_device(
            &machine,
            &mut devices,
            &mut mmio_specs,
            Box::new(Pmem::new(start, len)?),
            &MAPPED_FILE_ERRORS,
        )?;
    }

    if let Some(net_dev) = config.extra.net {
        let rx_wake = net_dev
            .clone_rx_wake_fd()
            .map_err(|e| Error::Io(e.kind()))?;
        let net_slot = attach_device(
            &machine,
            &mut devices,
            &mut mmio_specs,
            Box::new(net_dev),
            &NET_DEVICE_ERRORS,
        )?;
        net_slot.net_rx_wake = rx_wake;
    }

    let output_cap = if config.output_capacity == 0 {
        DEFAULT_OUTPUT_CAPACITY
    } else {
        config.output_capacity
    };

    Ok(UnbootedMachine {
        built_config,
        output_cap,
        agent_channel_peer,
        devices,
        machine,
        lazy_mapped,
        mem,
        mmio_specs,
        has_root_disk,
        root_read_only,
    })
}

struct AttachErrors {
    address: &'static str,
    irq_line: &'static str,
    overflow: &'static str,
}

const CONSOLE_ERRORS: AttachErrors = AttachErrors {
    address: "no virtio-mmio address available for console",
    irq_line: "no IRQ line available for console",
    overflow: "virtio-mmio console address overflow",
};

const ROOT_DISK_ERRORS: AttachErrors = AttachErrors {
    address: "no virtio-mmio address available for block",
    irq_line: "no IRQ line available for block",
    overflow: "virtio-mmio block address overflow",
};

const AGENT_CHANNEL_ERRORS: AttachErrors = AttachErrors {
    address: "no virtio-mmio address available for agent channel",
    irq_line: "no IRQ line available for agent channel",
    overflow: "virtio-mmio agent channel address overflow",
};

const EXTRA_DISK_ERRORS: AttachErrors = AttachErrors {
    address: "no virtio-mmio address available for extra disk",
    irq_line: "no IRQ line available for extra disk",
    overflow: "virtio-mmio extra disk address overflow",
};

const MAPPED_FILE_ERRORS: AttachErrors = AttachErrors {
    address: "no virtio-mmio address available for mapped file",
    irq_line: "no IRQ line available for mapped file",
    overflow: "virtio-mmio mapped file address overflow",
};

const NET_DEVICE_ERRORS: AttachErrors = AttachErrors {
    address: "no virtio-mmio address available for network device",
    irq_line: "no IRQ line available for network device",
    overflow: "virtio-mmio network device address overflow",
};

/// Gives `device` the next virtio-mmio slot, its interrupt line and its notification eventfd.
fn attach_device<'a, A: VividArch>(
    machine: &KvmMachine<A>,
    devices: &'a mut Vec<MmioDeviceSlot>,
    mmio_specs: &mut Vec<(u64, u32)>,
    device: Box<dyn VirtioDevice>,
    errors: &AttachErrors,
) -> Result<&'a mut MmioDeviceSlot, Error> {
    let slot_idx = u32::try_from(devices.len()).map_err(|_| Error::Device(errors.overflow))?;
    let base = A::virtio_mmio_addr(slot_idx)
        .ok_or(Error::Device(errors.address))?
        .raw();
    let end = base
        .checked_add(A::VIRTIO_MMIO_SIZE)
        .ok_or(Error::Device(errors.overflow))?;
    let irq_line =
        A::virtio_irq_line(&machine.irqchip, slot_idx).ok_or(Error::Device(errors.irq_line))?;
    let irq_fd = EventFd::new().map_err(Error::Platform)?;
    machine
        .vm
        .irqfd(irq_line, irq_fd.as_fd())
        .map_err(Error::Platform)?;
    let notify_fd = EventFd::new().map_err(Error::Platform)?;
    let notify_addr = base
        .checked_add(REG_QUEUE_NOTIFY)
        .ok_or(Error::Device(errors.overflow))?;
    machine
        .vm
        .ioeventfd(notify_addr, 4, notify_fd.as_fd())
        .map_err(Error::Platform)?;
    devices.push(MmioDeviceSlot {
        base,
        end,
        transport: Mutex::new(MmioTransport::new(device)?),
        irq: IrqFdInterrupt { fd: irq_fd },
        notify: notify_fd,
        console_handle: None,
        agent_socket: None,
        net_rx_wake: None,
    });
    mmio_specs.push((base, irq_line));
    devices.last_mut().ok_or(Error::Device(errors.overflow))
}

pub(super) fn finish_shared<A: VividArch>(
    unbooted: UnbootedMachine<A>,
    cmdline: String,
    missing_watches: Option<WatchedImage>,
) -> Arc<SharedState<A>> {
    let kickers = unbooted.machine.vcpus.iter().map(|v| v.kicker()).collect();
    let total_threads = unbooted.devices.len() + unbooted.machine.vcpus.len();
    Arc::new(SharedState {
        cmdline,
        built_config: unbooted.built_config,
        control: RunControl::new(total_threads),
        mmio_exits: AtomicU64::new(0),
        queue_notify_exits: AtomicU64::new(0),
        console_output: ConsoleOutput::new(unbooted.output_cap),
        serial_output: ConsoleOutput::new(unbooted.output_cap),
        serial: Mutex::new(Serial8250::new()),
        agent_channel_peer: Mutex::new(unbooted.agent_channel_peer),
        devices: unbooted.devices,
        kickers,
        machine: unbooted.machine,
        lazy_mapped: unbooted.lazy_mapped,
        _missing_watches: missing_watches,
        mem: unbooted.mem,
    })
}

/// Checks RAM against the view before allocating backing, and returns the limit for devices.
pub(super) fn physical_address_end<A: VividArch>(
    view: &[u8],
    ram_bytes: u64,
    regions: &[(GuestAddress, u64)],
) -> Result<u64, Error> {
    let limit = A::physical_address_end(view)?;
    // ram_regions returns ascending regions and checks their ends for overflow.
    if regions
        .last()
        .is_some_and(|&(base, len)| base.raw() + len > limit)
    {
        return Err(Error::RamSizeOverflow { bytes: ram_bytes });
    }
    Ok(limit)
}
