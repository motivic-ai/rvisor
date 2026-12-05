//! Snapshot restore validation and helper routines for a Vivid machine.

use std::io::{self, Read};
use std::os::unix::net::UnixStream;

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::{Kvm, Machine as KvmMachine};

use crate::agent_channel::AgentChannel;
use crate::console::{Console, ConsoleHandle};
use crate::device::VirtioDevice;
use crate::error::Error;
use crate::mem::GuestAddress;
use crate::mmio::{MmioTransportState, validate_transport_state_against_regions};
use crate::output::lock_unpoison;
use crate::pmem::Pmem;
use crate::snapshot::{DecodedSnapshot, check_config_match, decode_snapshot};

use super::MachineConfig;
use super::build::{SharedState, VividArch, physical_address_end, snapshot_config_from};
use super::mapped::{mapped_end, place_mapped};

pub(super) struct ValidatedRestore<'a, A: VividArch> {
    pub(super) regions: Vec<(GuestAddress, u64)>,
    pub(super) console_dev: Console,
    pub(super) console_handle: ConsoleHandle,
    pub(super) agent_channel: Option<(AgentChannel, UnixStream)>,
    pub(super) decoded: DecodedSnapshot<'a>,
    vm_cfg: A::VmConfig,
    vcpu_cfgs: Vec<A::VcpuConfig>,
}

impl<A: VividArch> ValidatedRestore<'_, A> {
    pub(super) fn build_machine(&self) -> Result<KvmMachine<A>, Error> {
        let kvm = Kvm::open().map_err(Error::Platform)?;
        let machine = A::build(&kvm, &self.vm_cfg, &self.vcpu_cfgs).map_err(Error::Platform)?;
        A::prepare_restore(&machine, self.decoded.machine_view, self.decoded.isa_state)?;
        Ok(machine)
    }
}

fn validate_next_transport(
    transports: &[MmioTransportState],
    next: &mut usize,
    dev: &dyn VirtioDevice,
    regions: &[(GuestAddress, u64)],
    missing_msg: &'static str,
) -> Result<(), Error> {
    let Some(state) = transports.get(*next) else {
        return Err(Error::SnapshotMalformed(missing_msg));
    };
    validate_transport_state_against_regions(
        dev.device_type(),
        dev.features(),
        dev.config_generation(),
        dev.queue_max_sizes(),
        state,
        regions,
    )?;
    *next += 1;
    Ok(())
}

pub(super) fn validate_restore_inputs<'a, A: VividArch>(
    config: &MachineConfig,
    state: &'a [u8],
) -> Result<ValidatedRestore<'a, A>, Error> {
    if config.vcpus == 0 || config.vcpus > A::MAX_VCPUS {
        return Err(Error::InvalidVcpuCount);
    }
    let regions = A::ram_regions(config.ram_bytes)?;
    let placed = place_mapped::<A>(config.ram_bytes, &config.extra.mapped, A::LAYOUT_END)?;
    let (console_dev, console_handle) = Console::new(
        config.console.output_capacity,
        config.console.input_capacity,
        config.console.input_queue_size,
    )?;
    if let Some(ac) = config.agent_channel {
        ac.validate()?;
    }
    let target_cfg = snapshot_config_from(config, placed.iter().map(|&(_, len)| len).collect());

    let decoded = decode_snapshot(A::SNAPSHOT_MAGIC, A::MAX_VCPUS, state)?;
    check_config_match(&decoded.config, &target_cfg)?;
    let limit = physical_address_end::<A>(decoded.machine_view, config.ram_bytes, &regions)?;
    // Devices are contiguous and in ascending order. Checking the last includes them all.
    if let Some(&(start, len)) = placed.last() {
        mapped_end(start, len, limit)?;
    }

    let expected_vm_cfg = A::vm_config(config.extra.cpu_tag.as_deref()).map_err(Error::Platform)?;
    let (vm_cfg, vcpu_cfgs) = A::decode_config(decoded.platform_config).map_err(Error::Platform)?;
    if vm_cfg != expected_vm_cfg {
        return Err(Error::SnapshotConfigMismatch {
            field: "platform_config.vm",
        });
    }
    if vcpu_cfgs.len() != usize::from(config.vcpus) {
        return Err(Error::SnapshotConfigMismatch {
            field: "platform_config.vcpus",
        });
    }

    // Match `GuestMemory::check_range`, which accepts both RAM and mapped device regions.
    let mut accessible_regions = Vec::with_capacity(regions.len() + placed.len());
    accessible_regions.extend_from_slice(&regions);
    accessible_regions.extend_from_slice(&placed);

    let transports = &decoded.devices.transports;
    let mut next_transport = 0;
    validate_next_transport(
        transports,
        &mut next_transport,
        &console_dev,
        &accessible_regions,
        "missing console transport state",
    )?;
    if let Some(block_dev) = config.root_disk.as_ref() {
        validate_next_transport(
            transports,
            &mut next_transport,
            block_dev,
            &accessible_regions,
            "missing block transport state",
        )?;
    }
    let agent_channel = match config.agent_channel {
        Some(ac) => {
            if transports.len() <= next_transport {
                return Err(Error::SnapshotMalformed(
                    "missing agent channel transport state",
                ));
            }
            let (agent_dev, peer) = AgentChannel::pair(ac.input_queue_size)?;
            validate_next_transport(
                transports,
                &mut next_transport,
                &agent_dev,
                &accessible_regions,
                "missing agent channel transport state",
            )?;
            Some((agent_dev, peer))
        }
        None => None,
    };
    for disk in &config.extra.disks {
        validate_next_transport(
            transports,
            &mut next_transport,
            disk,
            &accessible_regions,
            "missing extra disk transport state",
        )?;
    }
    for &(start, len) in &placed {
        let pmem = Pmem::new(start, len)?;
        validate_next_transport(
            transports,
            &mut next_transport,
            &pmem,
            &accessible_regions,
            "missing mapped device transport state",
        )?;
    }
    if let Some(net_dev) = config.extra.net.as_ref() {
        validate_next_transport(
            transports,
            &mut next_transport,
            net_dev,
            &accessible_regions,
            "missing net transport state",
        )?;
    }

    Ok(ValidatedRestore {
        regions,
        console_dev,
        console_handle,
        agent_channel,
        decoded,
        vm_cfg,
        vcpu_cfgs,
    })
}

pub(super) fn restore_into_shared<A: VividArch>(
    shared: &SharedState<A>,
    decoded: &DecodedSnapshot<'_>,
    ram: Option<&mut dyn Read>,
) -> Result<(), Error> {
    if decoded.devices.transports.len() != shared.devices.len() {
        return Err(Error::SnapshotMalformed("virtio transport count mismatch"));
    }

    if let Some(ram) = ram {
        shared.mem.fill_all_from(ram, true)?;
    }
    A::restore_state(&shared.machine, decoded.isa_state).map_err(Error::Platform)?;
    lock_unpoison(&shared.serial).restore(decoded.devices.serial)?;

    for (dev, state) in shared.devices.iter().zip(&decoded.devices.transports) {
        let active = {
            let mut transport = lock_unpoison(&dev.transport);
            transport.restore(state, &shared.mem)?;
            transport.is_active()
        };
        // Re-assert pending virtio IRQ after ISA restore in case the irqfd workqueue had not yet
        // latched it into the interrupt controller (IOAPIC/LAPIC or vGIC) before pause.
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

/// Maps guest physical `(addr, width)` accesses into sorted, merged, page-aligned
/// `(image_offset, len)` ranges across `regions`.
pub(super) fn touched_pages_for_regions(
    regions: &[(GuestAddress, u64)],
    accesses: &[(u64, u64)],
    page: u64,
) -> Vec<(u64, u64)> {
    let mut pages = Vec::new();
    let mut image_base = 0;
    for &(base, len) in regions {
        let region_start = base.raw();
        let region_end = region_start.saturating_add(len);
        for &(addr, width) in accesses {
            if width == 0 || len == 0 {
                continue;
            }
            let access_end = addr.saturating_add(width);
            let overlap_start = addr.max(region_start);
            let overlap_end = access_end.min(region_end);
            if overlap_start < overlap_end {
                let first_off = overlap_start - region_start;
                let last_off = overlap_end - region_start - 1;
                pages.extend((first_off / page..=last_off / page).map(|p| image_base + p * page));
            }
        }
        image_base += len;
    }
    pages.sort_unstable();
    pages.dedup();
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for off in pages {
        match ranges.last_mut() {
            Some((start, len)) if *start + *len == off => *len += page,
            _ => ranges.push((off, page)),
        }
    }
    ranges
}

pub(super) fn io_error_to_platform(err: &io::Error) -> PlatformError {
    if let Some(code) = err.raw_os_error() {
        return PlatformError::Backend(code);
    }
    match err.kind() {
        io::ErrorKind::OutOfMemory => PlatformError::OutOfMemory,
        io::ErrorKind::InvalidInput => PlatformError::InvalidArgument,
        io::ErrorKind::Unsupported => PlatformError::Unsupported,
        _ => PlatformError::Backend(5), // EIO
    }
}

#[cfg(test)]
#[path = "restore_test.rs"]
mod tests;
