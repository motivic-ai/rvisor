//! In-place snapshot rollback for a running Vivid [`Machine`].
//!
//! Pauses every vCPU and device thread, validates the target snapshot non-destructively before
//! mutating any live state, discards dirty guest RAM, reloads target RAM pieces, invokes the
//! architecture's in-place vCPU/IRQCHIP reset, restores serial and virtio-mmio transports,
//! replaces the agent-channel Unix socket pair so stale pre-rollback bytes cannot leak, and
//! resumes execution under the exact same KVM VM and threads.

use std::os::unix::net::UnixStream;

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::dirty_page_bytes;

use crate::error::Error;
use crate::output::lock_unpoison;
use crate::ram_image::{RamPiece, plan_ram_pieces};
use crate::snapshot::{check_config_match, decode_snapshot};

use super::build::VividArch;
use super::{Machine, MachineExit};

/// Rolls a running Vivid [`Machine`] back to `state` + `pieces` in place.
///
/// - Any validation failure (including `PlatformError::Unsupported` on architectures without
///   in-place vCPU reset, or active `userfaultfd` watches) resumes the machine untouched and
///   returns `Err` with `!machine.has_ended()`.
/// - `apply_disk` runs after all pre-validations succeed while every vCPU and virtio-blk thread
///   is parked.
/// - Any error once mutation has begun fails closed by ending the machine (`machine.has_ended()`)
///   so a half-restored guest is never resumed.
pub(super) fn rollback_mapped_in_place<A, F>(
    machine: &mut Machine<A>,
    state: &[u8],
    pieces: &[RamPiece<'_>],
    apply_disk: F,
) -> Result<Option<UnixStream>, Error>
where
    A: VividArch,
    F: FnOnce() -> Result<(), Error>,
{
    if machine.shared._missing_watches.is_some()
        || machine.shared.lazy_mapped.iter().any(Option::is_some)
    {
        return Err(Error::Platform(PlatformError::Unsupported));
    }

    machine.pause()?;

    // Phase 1: strictly non-destructive validation. Any failure resumes the live VM untouched.
    let pre = (|| {
        let decoded = decode_snapshot(A::SNAPSHOT_MAGIC, A::MAX_VCPUS, state)?;
        check_config_match(&decoded.config, &machine.shared.built_config)?;

        let decoded_cfg = A::decode_config(decoded.platform_config).map_err(Error::Platform)?;
        if decoded_cfg != machine.shared.machine.config {
            return Err(Error::SnapshotConfigMismatch {
                field: "platform_config",
            });
        }

        if decoded.devices.transports.len() != machine.shared.devices.len() {
            return Err(Error::SnapshotMalformed("virtio transport count mismatch"));
        }

        let accessible = machine.shared.mem.accessible_regions();
        for (dev, tr_state) in machine
            .shared
            .devices
            .iter()
            .zip(&decoded.devices.transports)
        {
            let transport = lock_unpoison(&dev.transport);
            transport.validate_state_against_regions(tr_state, &accessible)?;
        }

        let regions = machine.shared.mem.region_layout();
        let planned = plan_ram_pieces(&regions, pieces, dirty_page_bytes())?;

        // Checks machine view, locks parked vCPUs, validates ISA state and TSC frequency.
        A::prepare_rollback(
            &machine.shared.machine,
            decoded.machine_view,
            decoded.isa_state,
        )?;

        Ok((decoded, planned))
    })();

    let (decoded, planned) = match pre {
        Ok(ok) => ok,
        Err(err) => {
            machine.resume();
            return Err(err);
        }
    };

    // Phase 2: point of no return — overwrite disk, reset RAM, reset vCPUs/IRQCHIP, restore devices.
    // On any error, fail closed (`request_end`) so partially mutated state is never resumed.
    let applied: Result<Option<UnixStream>, Error> = (|| {
        apply_disk()?;

        if machine.shared.mem.all_reserved() {
            machine.shared.mem.reset_and_map_pieces(&planned)?;
        } else {
            machine.shared.mem.fill_all_from_pieces(&planned)?;
        }

        A::restore_state_in_place(&machine.shared.machine, decoded.isa_state)
            .map_err(Error::Platform)?;

        lock_unpoison(&machine.shared.serial).restore(decoded.devices.serial)?;

        let mut new_agent_peer = None;
        for (dev, tr_state) in machine
            .shared
            .devices
            .iter()
            .zip(&decoded.devices.transports)
        {
            let active = {
                let mut transport = lock_unpoison(&dev.transport);
                transport.clear_for_rollback();
                if let Some(agent_sock) = &dev.agent_socket {
                    new_agent_peer = Some(agent_sock.replace_socket_pair()?);
                }
                transport.restore(tr_state, &machine.shared.mem)?;
                transport.is_active()
            };
            if tr_state.interrupt_status != 0 {
                dev.signal_irq();
            }
            if active {
                dev.signal_notify();
            }
        }
        Ok(new_agent_peer)
    })();

    match applied {
        Ok(peer) => {
            machine.resume();
            Ok(peer)
        }
        Err(err) => {
            machine.shared.request_end(MachineExit::Stopped);
            machine.join_threads();
            Err(err)
        }
    }
}
