//! Traits implemented by virtio devices and transport interrupt sinks.

use crate::error::Error;
use crate::mem::GuestMemory;
use crate::queue::Queue;

/// Sink used by a [`VirtioDevice`] to assert guest interrupts through its transport.
pub trait Interrupt {
    /// Signals that one or more buffers have been placed in a used ring (`VIRTIO_MMIO_INT_VRING`).
    fn signal_used_queue(&self);
    /// Signals that the device configuration space or status changed (`VIRTIO_MMIO_INT_CONFIG`).
    fn signal_config_change(&self);
}

/// Device-specific behaviour plugged into a [`crate::MmioTransport`].
pub trait VirtioDevice: Send {
    /// Virtio device type identifier reported in `DeviceID` (e.g. 2 for block, 3 for console).
    fn device_type(&self) -> u32;

    /// Device-specific feature bits offered by this device.
    ///
    /// The transport automatically adds `VIRTIO_F_VERSION_1` and masks out unimplemented
    /// transport feature bits.
    fn features(&self) -> u64;

    /// Maximum queue size for each virtqueue exposed by this device.
    fn queue_max_sizes(&self) -> &[u16];

    /// Reads bytes from device-specific configuration space starting at `offset`.
    fn read_config(&self, offset: u64, data: &mut [u8]);

    /// Writes bytes to device-specific configuration space starting at `offset`.
    fn write_config(&mut self, offset: u64, data: &[u8]);

    /// Configuration atomicity counter reported in `ConfigGeneration` (`0x0fc`).
    fn config_generation(&self) -> u32 {
        0
    }

    /// Called when the driver sets `DRIVER_OK` with the negotiated `features`.
    ///
    /// At least one queue is validated and ready if [`Self::queue_max_sizes`] is non-empty.
    fn activate(&mut self, features: u64) -> Result<(), Error>;

    /// Called when the driver notifies `queue` while the device is active.
    ///
    /// Returns `Ok(true)` if the device stopped due to a per-call work budget while more ready
    /// work remains (so a device thread should re-schedule another pass after releasing its lock),
    /// and `Ok(false)` otherwise.
    fn queue_notify(
        &mut self,
        queue: usize,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error>;

    /// Called when host-side activity may allow an active device to make progress without a
    /// guest queue notification.
    ///
    /// Returns `Ok(true)` if more budgeted work remains after this call.
    fn host_event(
        &mut self,
        _queues: &mut [Queue],
        _mem: &GuestMemory,
        _irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        Ok(false)
    }

    /// Advances any in-flight chain without popping new ones; returns `Ok(true)` if one remains.
    fn finish_pending(
        &mut self,
        _queues: &mut [Queue],
        _mem: &GuestMemory,
        _irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        Ok(false)
    }

    /// Returns `true` if the device holds an in-flight descriptor chain beyond its virtqueues.
    fn has_in_flight(&self) -> bool {
        false
    }

    /// Arms host-side wakeup notifications before the device thread blocks in `poll`.
    ///
    /// Returns `Ok(true)` if host-side work is already ready so the caller should dispatch
    /// [`Self::host_event`] immediately without sleeping, and `Ok(false)` otherwise.
    fn arm_host_wakeup(&mut self, _queues: &[Queue], _mem: &GuestMemory) -> Result<bool, Error> {
        Ok(false)
    }

    /// Resets device-internal state after the driver writes `0` to `Status`.
    fn reset(&mut self);
}

/// Copies bytes from a static device configuration buffer `cfg` starting at `offset` into `data`,
/// zero-filling any bytes past the end of `cfg` or past `u64` / `usize` overflow.
pub(crate) fn read_config_slice(cfg: &[u8], offset: u64, data: &mut [u8]) {
    for (i, dst) in data.iter_mut().enumerate() {
        let pos = offset
            .checked_add(i as u64)
            .and_then(|v| usize::try_from(v).ok());
        *dst = pos.and_then(|p| cfg.get(p).copied()).unwrap_or(0);
    }
}
