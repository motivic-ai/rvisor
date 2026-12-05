//! Device and vCPU execution loops for a Vivid machine.

use core::sync::atomic::Ordering;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::Arc;

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::{MachineArch, POLLIN, POLLOUT, PollFd, VcpuFd, VmExit, poll_fds};

use crate::agent_channel::AgentSocket;
use crate::console::{ConsoleHandle, RX_QUEUE, TX_QUEUE};
use crate::device::Interrupt;
use crate::error::Error;
use crate::mem::GuestMemory;
use crate::mmio::{MmioTransport, REG_QUEUE_NOTIFY};
use crate::net::NET_RX_QUEUE;
use crate::output::{ConsoleOutput, lock_unpoison};
use crate::queue::Queue;

use super::build::{ExitAction, SharedState, VividArch};
use super::lifecycle::{Lifecycle, MmioDeviceSlot, RunControl};
use super::{FatalExit, MachineExit};

// Bounded per-exit drain iterations for the virtio console output ring.
const CONSOLE_DRAIN_CHUNK: usize = 4096;
pub(super) const CONSOLE_DRAIN_MAX_PASSES: usize = 512;

// Upper bound on exits KVM can produce while finishing one in-progress
// instruction inside `VcpuFd::settle`.
const MAX_SETTLE_EXITS: usize = 512;

fn drain_ring_to_output(handle: &ConsoleHandle, output: &ConsoleOutput, buf: &mut [u8]) {
    loop {
        let n = handle.read_output(buf);
        if n == 0 {
            break;
        }
        if let Some(bytes) = buf.get(..n) {
            output.push(bytes);
        }
    }
}

pub(super) fn drain_console(
    transport: &mut MmioTransport,
    handle: &ConsoleHandle,
    output: &ConsoleOutput,
    mem: &GuestMemory,
    irq: &dyn Interrupt,
    control: &RunControl,
) -> bool {
    let mut buf = [0u8; CONSOLE_DRAIN_CHUNK];
    let mut more = false;
    for _ in 0..CONSOLE_DRAIN_MAX_PASSES {
        let n = handle.read_output(&mut buf);
        if n == 0 {
            return more;
        }
        if let Some(bytes) = buf.get(..n) {
            output.push(bytes);
        }
        if control.lifecycle() != Lifecycle::Running {
            break;
        }
        more = transport.is_active() && transport.host_event(mem, irq);
    }
    // Finish any in-flight TX chain and flush the ring without popping new chains.
    loop {
        drain_ring_to_output(handle, output, &mut buf);
        if !transport.is_active() || !transport.finish_pending(mem, irq) {
            break;
        }
    }
    drain_ring_to_output(handle, output, &mut buf);
    transport.is_active()
}

fn queue_has_available(q: &Queue, mem: &GuestMemory) -> Result<bool, PlatformError> {
    if !q.is_ready() {
        return Ok(false);
    }
    match q.has_available(mem) {
        Ok(avail) => Ok(avail),
        Err(Error::Platform(err)) => Err(err),
        Err(_) => Ok(false),
    }
}

/// Returns the platform error a device event got from guest memory, if that ended the loop.
pub(super) fn run_device_loop(
    dev: &MmioDeviceSlot,
    control: &RunControl,
    mem: &GuestMemory,
    console_output: &ConsoleOutput,
) -> Option<PlatformError> {
    loop {
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                if !control.park_until_resumed_or_ended() {
                    break;
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        if let Err(err) = dev.notify.wait() {
            return (control.lifecycle() != Lifecycle::Ended).then_some(err);
        }
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                // Preserve any guest notification that coalesced into `wait()`.
                let _ = dev.notify.signal();
                continue;
            }
            Lifecycle::Running => {}
        }

        let (more, failed) = {
            let mut transport = lock_unpoison(&dev.transport);
            let queue_count = transport.queues().len();
            let mut more = false;
            for q_idx in 0..queue_count {
                if transport.notify_queue(q_idx, mem, &dev.irq) {
                    more = true;
                }
            }
            if let Some(handle) = &dev.console_handle
                && drain_console(
                    &mut transport,
                    handle,
                    console_output,
                    mem,
                    &dev.irq,
                    control,
                )
            {
                more = true;
            }
            (more, transport.take_host_error())
        };
        if failed.is_some() {
            return failed;
        }

        if more && control.lifecycle() != Lifecycle::Ended {
            let _ = dev.notify.signal();
        }
    }
    None
}

pub(super) fn agent_channel_poll_state(
    dev: &MmioDeviceSlot,
    agent_sock: &AgentSocket,
    mem: &GuestMemory,
) -> Result<(bool, i16), PlatformError> {
    let transport = lock_unpoison(&dev.transport);
    if !transport.is_active() {
        return Ok((false, 0));
    }
    let rx_avail = match transport.queues().get(RX_QUEUE) {
        Some(q) => queue_has_available(q, mem)?,
        None => false,
    };
    if agent_sock.rx_staged() && rx_avail {
        return Ok((true, 0));
    }
    let mut events: i16 = 0;
    if rx_avail && !agent_sock.peer_read_eof() {
        events |= POLLIN;
    }
    if !agent_sock.peer_write_closed() {
        let tx_ready = match transport.queues().get(TX_QUEUE) {
            Some(q) if q.is_ready() => agent_sock.tx_pending() || queue_has_available(q, mem)?,
            _ => false,
        };
        if tx_ready {
            events |= POLLOUT;
        }
    }
    Ok((false, events))
}

/// Returns the platform error a device event got from guest memory, if that ended the loop.
fn run_agent_channel_loop(
    dev: &MmioDeviceSlot,
    agent_sock: &AgentSocket,
    control: &RunControl,
    mem: &GuestMemory,
) -> Option<PlatformError> {
    loop {
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                if !control.park_until_resumed_or_ended() {
                    break;
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let (staged_ready, sock_events) = match agent_channel_poll_state(dev, agent_sock, mem) {
            Ok(state) => state,
            Err(err) => return Some(err),
        };
        let notify_ready = if staged_ready {
            false
        } else if sock_events != 0 {
            let stream = agent_sock.stream();
            let mut fds = [
                PollFd::new(dev.notify.as_fd(), POLLIN),
                PollFd::new(stream.as_fd(), sock_events),
            ];
            if let Err(err) = poll_fds(&mut fds) {
                return (control.lifecycle() != Lifecycle::Ended).then_some(err);
            }
            fds[0].revents() != 0
        } else {
            let mut fds = [PollFd::new(dev.notify.as_fd(), POLLIN)];
            if let Err(err) = poll_fds(&mut fds) {
                return (control.lifecycle() != Lifecycle::Ended).then_some(err);
            }
            fds[0].revents() != 0
        };

        if notify_ready && let Err(err) = dev.notify.wait() {
            return (control.lifecycle() != Lifecycle::Ended).then_some(err);
        }
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                // Preserve any guest notification that coalesced into `wait()`.
                if notify_ready {
                    let _ = dev.notify.signal();
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let (more, failed) = {
            let mut transport = lock_unpoison(&dev.transport);
            (
                transport.host_event(mem, &dev.irq),
                transport.take_host_error(),
            )
        };
        if failed.is_some() {
            return failed;
        }
        if more && control.lifecycle() != Lifecycle::Ended {
            let _ = dev.notify.signal();
        }
    }
    None
}

/// Returns the platform error a device event got from guest memory, if that ended the loop.
pub(super) fn run_net_loop(
    dev: &MmioDeviceSlot,
    rx_wake_fd: BorrowedFd<'_>,
    control: &RunControl,
    mem: &GuestMemory,
) -> Option<PlatformError> {
    loop {
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                if !control.park_until_resumed_or_ended() {
                    break;
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let (poll_rx, ready_now, host_err) = {
            let mut transport = lock_unpoison(&dev.transport);
            if !transport.is_active() {
                (false, false, None)
            } else {
                let rx_avail = match transport.queues().get(NET_RX_QUEUE) {
                    Some(q) => match queue_has_available(q, mem) {
                        Ok(avail) => avail,
                        Err(err) => return Some(err),
                    },
                    None => false,
                };
                if !rx_avail {
                    (false, false, None)
                } else {
                    match transport.arm_host_wakeup(mem) {
                        Ok(true) => (true, true, None),
                        Ok(false) => (true, false, None),
                        Err(Error::Platform(err)) => (false, false, Some(err)),
                        // Non-platform arming failure (e.g., transient backend I/O error): fall
                        // back to polling both `notify` and `rx_wake_fd` so the next host event
                        // or guest kick still wakes the loop without ending the machine.
                        Err(_) => (true, false, None),
                    }
                }
            }
        };
        if host_err.is_some() {
            return host_err;
        }

        let notify_ready = if ready_now {
            false
        } else if poll_rx {
            let mut fds = [
                PollFd::new(dev.notify.as_fd(), POLLIN),
                PollFd::new(rx_wake_fd, POLLIN),
            ];
            if let Err(err) = poll_fds(&mut fds) {
                return (control.lifecycle() != Lifecycle::Ended).then_some(err);
            }
            fds[0].revents() != 0
        } else {
            let mut fds = [PollFd::new(dev.notify.as_fd(), POLLIN)];
            if let Err(err) = poll_fds(&mut fds) {
                return (control.lifecycle() != Lifecycle::Ended).then_some(err);
            }
            fds[0].revents() != 0
        };

        if notify_ready && let Err(err) = dev.notify.wait() {
            return (control.lifecycle() != Lifecycle::Ended).then_some(err);
        }
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                // Preserve any guest notification that coalesced into `wait()`.
                if notify_ready {
                    let _ = dev.notify.signal();
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let (more, failed) = {
            let mut transport = lock_unpoison(&dev.transport);
            (
                transport.host_event(mem, &dev.irq),
                transport.take_host_error(),
            )
        };
        if failed.is_some() {
            return failed;
        }
        if more && control.lifecycle() != Lifecycle::Ended {
            let _ = dev.notify.signal();
        }
    }
    None
}

pub(super) fn device_loop<A: VividArch>(shared: Arc<SharedState<A>>, slot_idx: usize) {
    let Some(dev) = shared.devices.get(slot_idx) else {
        return;
    };
    let failed = if let Some(agent_sock) = &dev.agent_socket {
        run_agent_channel_loop(dev, agent_sock, &shared.control, &shared.mem)
    } else if let Some(rx_wake_fd) = &dev.net_rx_wake {
        run_net_loop(dev, rx_wake_fd.as_fd(), &shared.control, &shared.mem)
    } else {
        run_device_loop(dev, &shared.control, &shared.mem, &shared.console_output)
    };
    if let Some(error) = failed {
        shared.request_end(MachineExit::DeviceError {
            device: slot_idx as u32,
            error,
        });
    }
}

enum MmioResult {
    Handled,
    Unhandled,
    DeviceError { device: u32, error: PlatformError },
}

fn handle_mmio<A: MachineArch>(
    shared: &SharedState<A>,
    vcpu_idx: usize,
    addr: u64,
    len: u8,
    write: bool,
    data: &[u8; 8],
) -> Result<MmioResult, PlatformError> {
    shared.mmio_exits.fetch_add(1, Ordering::Relaxed);
    let access_len = usize::from(len);
    let access_end = addr.checked_add(u64::from(len));
    let slot = access_end.and_then(|end| {
        shared
            .devices
            .iter()
            .enumerate()
            .find(|(_, dev)| addr >= dev.base && end <= dev.end)
    });

    if let Some((slot_idx, dev)) = slot {
        let offset = addr - dev.base;
        if write && len == 4 && offset == REG_QUEUE_NOTIFY {
            shared.queue_notify_exits.fetch_add(1, Ordering::Relaxed);
        }
        let mut transport = lock_unpoison(&dev.transport);
        if write {
            let was_active = transport.is_active();
            if let Some(slice) = data.get(..access_len) {
                transport.write(offset, slice, &shared.mem, &dev.irq);
            }
            let failed = transport.take_host_error();
            let activated = !was_active && transport.is_active();
            drop(transport);
            if let Some(error) = failed {
                return Ok(MmioResult::DeviceError {
                    device: slot_idx as u32,
                    error,
                });
            }
            if activated {
                let _ = dev.notify.signal();
            }
        } else {
            let mut out = [0u8; 8];
            if let Some(slice) = out.get_mut(..access_len) {
                transport.read(offset, slice);
                drop(transport);
                if let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx) {
                    vcpu.complete_read(slice)?;
                }
            }
        }
        return Ok(MmioResult::Handled);
    }

    Ok(MmioResult::Unhandled)
}

fn handle_isa_exit<A: VividArch>(shared: &SharedState<A>, vcpu_idx: usize, exit: VmExit) -> bool {
    let vcpu_id = vcpu_idx as u32;
    match A::handle_exit(shared, vcpu_idx, exit) {
        Ok(ExitAction::Continue) => true,
        Ok(ExitAction::End(outcome)) => {
            shared.request_end(outcome);
            false
        }
        Ok(ExitAction::Unhandled) => match exit {
            VmExit::Mmio { len, write, .. } => {
                if !write {
                    let ones = [0xffu8; 8];
                    if let Some(slice) = ones.get(..usize::from(len))
                        && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
                        && let Err(err) = vcpu.complete_read(slice)
                    {
                        shared.request_end(MachineExit::Error {
                            vcpu: vcpu_id,
                            exit: FatalExit::Platform(err),
                        });
                        return false;
                    }
                }
                true
            }
            other => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::VmExit(other),
                });
                false
            }
        },
        Err(err) => {
            shared.request_end(MachineExit::Error {
                vcpu: vcpu_id,
                exit: FatalExit::Platform(err),
            });
            false
        }
    }
}

fn handle_vcpu_exit<A: VividArch>(shared: &SharedState<A>, vcpu_idx: usize, exit: VmExit) -> bool {
    let vcpu_id = vcpu_idx as u32;
    match exit {
        VmExit::Interrupted => true,
        VmExit::Mmio {
            addr,
            len,
            write,
            data,
        } => match handle_mmio(shared, vcpu_idx, addr, len, write, &data) {
            Ok(MmioResult::Handled) => true,
            Ok(MmioResult::Unhandled) => handle_isa_exit(shared, vcpu_idx, exit),
            Ok(MmioResult::DeviceError { device, error }) => {
                shared.request_end(MachineExit::DeviceError { device, error });
                false
            }
            Err(err) => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::Platform(err),
                });
                false
            }
        },
        other => handle_isa_exit(shared, vcpu_idx, other),
    }
}

fn settle_vcpu<A: VividArch>(shared: &SharedState<A>, vcpu_idx: usize, vcpu: &VcpuFd) -> bool {
    let vcpu_id = vcpu_idx as u32;
    for _ in 0..MAX_SETTLE_EXITS {
        if shared.control.lifecycle() == Lifecycle::Ended {
            return false;
        }
        match vcpu.settle() {
            Ok(None) => return true,
            Ok(Some(exit)) => {
                if !handle_vcpu_exit(shared, vcpu_idx, exit) {
                    return false;
                }
            }
            Err(err) => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::Platform(err),
                });
                return false;
            }
        }
    }
    shared.request_end(MachineExit::Error {
        vcpu: vcpu_id,
        exit: FatalExit::Platform(PlatformError::InvalidArgument),
    });
    false
}

pub(super) fn vcpu_loop<A: VividArch>(shared: Arc<SharedState<A>>, vcpu_idx: usize) {
    let vcpu_id = vcpu_idx as u32;
    let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx) else {
        shared.request_end(MachineExit::Error {
            vcpu: vcpu_id,
            exit: FatalExit::Platform(PlatformError::InvalidArgument),
        });
        return;
    };

    loop {
        match shared.control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                if !settle_vcpu(&shared, vcpu_idx, vcpu)
                    || !shared.control.park_until_resumed_or_ended()
                {
                    break;
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let exit = match vcpu.run() {
            Ok(exit) => exit,
            Err(err) => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::Platform(err),
                });
                break;
            }
        };

        if !handle_vcpu_exit(&shared, vcpu_idx, exit) {
            break;
        }
    }
}
