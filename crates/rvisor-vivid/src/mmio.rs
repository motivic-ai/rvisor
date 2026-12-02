//! Virtio-over-MMIO version 2 transport (virtio 1.2, sections 2.1, 2.2, 3.1, and 4.2.2).

use core::sync::atomic::{AtomicU32, Ordering};

use crate::device::{Interrupt, VirtioDevice};
use crate::error::Error;
use crate::mem::GuestMemory;
use crate::queue::Queue;

/// Virtio MMIO magic value (`"virt"` in little-endian).
pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
/// Virtio MMIO transport version (modern non-legacy version 2).
pub const VIRTIO_MMIO_VERSION: u32 = 2;
/// Vendor ID reported in `VendorID` (`"RVIS"` in ASCII big-endian for rvisor).
pub const VIRTIO_MMIO_VENDOR_ID: u32 = 0x5256_4953;

/// Feature bit 28: indirect descriptor tables (`VIRTIO_RING_F_INDIRECT_DESC`, not offered).
pub const VIRTIO_RING_F_INDIRECT_DESC: u64 = 1 << 28;
/// Feature bit 29: event index suppression (`VIRTIO_RING_F_EVENT_IDX`, not offered).
pub const VIRTIO_RING_F_EVENT_IDX: u64 = 1 << 29;
/// Feature bit 32: virtio 1.0+ specification compliance (`VIRTIO_F_VERSION_1`).
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
/// Feature bit 34: packed virtqueue layout (`VIRTIO_F_RING_PACKED`, not offered).
pub const VIRTIO_F_RING_PACKED: u64 = 1 << 34;
/// Feature bit 40: individual virtqueue reset (`VIRTIO_F_RING_RESET`, not offered).
pub const VIRTIO_F_RING_RESET: u64 = 1 << 40;

const UNSUPPORTED_TRANSPORT_FEATURES: u64 = VIRTIO_RING_F_INDIRECT_DESC
    | VIRTIO_RING_F_EVENT_IDX
    | VIRTIO_F_RING_PACKED
    | VIRTIO_F_RING_RESET;

/// Device status bit: guest OS found the device (`VIRTIO_CONFIG_S_ACKNOWLEDGE`).
pub const STATUS_ACKNOWLEDGE: u32 = 0x01;
/// Device status bit: guest OS knows how to drive the device (`VIRTIO_CONFIG_S_DRIVER`).
pub const STATUS_DRIVER: u32 = 0x02;
/// Device status bit: driver setup is complete and device is live (`VIRTIO_CONFIG_S_DRIVER_OK`).
pub const STATUS_DRIVER_OK: u32 = 0x04;
/// Device status bit: driver acknowledged features (`VIRTIO_CONFIG_S_FEATURES_OK`).
pub const STATUS_FEATURES_OK: u32 = 0x08;
/// Device status bit: device encountered an unrecoverable error (`VIRTIO_CONFIG_S_NEEDS_RESET`).
pub const STATUS_DEVICE_NEEDS_RESET: u32 = 0x40;
/// Device status bit: driver gave up on the device (`VIRTIO_CONFIG_S_FAILED`).
pub const STATUS_FAILED: u32 = 0x80;

const VALID_DRIVER_STATUS_BITS: u32 =
    STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_DRIVER_OK | STATUS_FEATURES_OK | STATUS_FAILED;

/// Interrupt status bit 0: used buffer notification (`VIRTIO_MMIO_INT_VRING`).
pub const INTERRUPT_VRING: u32 = 1 << 0;
/// Interrupt status bit 1: configuration change notification (`VIRTIO_MMIO_INT_CONFIG`).
pub const INTERRUPT_CONFIG: u32 = 1 << 1;

const INTERRUPT_MASK: u32 = INTERRUPT_VRING | INTERRUPT_CONFIG;

/// MMIO register offset: `MagicValue` (R).
pub const REG_MAGIC_VALUE: u64 = 0x000;
/// MMIO register offset: `Version` (R).
pub const REG_VERSION: u64 = 0x004;
/// MMIO register offset: `DeviceID` (R).
pub const REG_DEVICE_ID: u64 = 0x008;
/// MMIO register offset: `VendorID` (R).
pub const REG_VENDOR_ID: u64 = 0x00c;
/// MMIO register offset: `DeviceFeatures` (R).
pub const REG_DEVICE_FEATURES: u64 = 0x010;
/// MMIO register offset: `DeviceFeaturesSel` (W).
pub const REG_DEVICE_FEATURES_SEL: u64 = 0x014;
/// MMIO register offset: `DriverFeatures` (W).
pub const REG_DRIVER_FEATURES: u64 = 0x020;
/// MMIO register offset: `DriverFeaturesSel` (W).
pub const REG_DRIVER_FEATURES_SEL: u64 = 0x024;
/// MMIO register offset: `QueueSel` (W).
pub const REG_QUEUE_SEL: u64 = 0x030;
/// MMIO register offset: `QueueNumMax` (R).
pub const REG_QUEUE_NUM_MAX: u64 = 0x034;
/// MMIO register offset: `QueueNum` (W).
pub const REG_QUEUE_NUM: u64 = 0x038;
/// MMIO register offset: `QueueReady` (RW).
pub const REG_QUEUE_READY: u64 = 0x044;
/// MMIO register offset: `QueueNotify` (W).
pub const REG_QUEUE_NOTIFY: u64 = 0x050;
/// MMIO register offset: `InterruptStatus` (R).
pub const REG_INTERRUPT_STATUS: u64 = 0x060;
/// MMIO register offset: `InterruptACK` (W).
pub const REG_INTERRUPT_ACK: u64 = 0x064;
/// MMIO register offset: `Status` (RW).
pub const REG_STATUS: u64 = 0x070;
/// MMIO register offset: `QueueDescLow` (W).
pub const REG_QUEUE_DESC_LOW: u64 = 0x080;
/// MMIO register offset: `QueueDescHigh` (W).
pub const REG_QUEUE_DESC_HIGH: u64 = 0x084;
/// MMIO register offset: `QueueDriverLow` / `QueueAvailLow` (W).
pub const REG_QUEUE_DRIVER_LOW: u64 = 0x090;
/// MMIO register offset: `QueueDriverHigh` / `QueueAvailHigh` (W).
pub const REG_QUEUE_DRIVER_HIGH: u64 = 0x094;
/// MMIO register offset: `QueueDeviceLow` / `QueueUsedLow` (W).
pub const REG_QUEUE_DEVICE_LOW: u64 = 0x0a0;
/// MMIO register offset: `QueueDeviceHigh` / `QueueUsedHigh` (W).
pub const REG_QUEUE_DEVICE_HIGH: u64 = 0x0a4;
/// MMIO register offset: `ConfigGeneration` (R).
pub const REG_CONFIG_GENERATION: u64 = 0x0fc;
/// MMIO offset where device-specific configuration space begins (`VIRTIO_MMIO_CONFIG`).
pub const REG_CONFIG: u64 = 0x100;

struct TransportInterrupt<'a> {
    status: &'a AtomicU32,
    inner: &'a dyn Interrupt,
}

impl Interrupt for TransportInterrupt<'_> {
    fn signal_used_queue(&self) {
        self.status.fetch_or(INTERRUPT_VRING, Ordering::Release);
        self.inner.signal_used_queue();
    }

    fn signal_config_change(&self) {
        self.status.fetch_or(INTERRUPT_CONFIG, Ordering::Release);
        self.inner.signal_config_change();
    }
}

/// Virtio-over-MMIO version 2 transport wrapping one [`VirtioDevice`] and its split virtqueues.
///
/// Both [`Self::read`] and [`Self::write`] are total functions of their inputs: invalid widths,
/// unassigned offsets, out-of-order state transitions, and malformed queue configurations fail
/// closed without panicking. Any queue fault during [`VirtioDevice::queue_notify`] sets
/// [`STATUS_DEVICE_NEEDS_RESET`], signals a configuration change interrupt, and refuses all
/// further writes except `Status = 0` (reset) and `InterruptACK` until the driver resets the
/// device.
pub struct MmioTransport {
    device: Box<dyn VirtioDevice>,
    queues: Vec<Queue>,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    unsupported_driver_features: bool,
    queue_sel: u32,
    interrupt_status: AtomicU32,
    activated: bool,
}

impl MmioTransport {
    /// Creates a new MMIO transport for `device`.
    ///
    /// Fails with [`Error::InvalidQueueSize`] if any entry in [`VirtioDevice::queue_max_sizes`]
    /// is zero, not a power of two, or larger than [`crate::queue::MAX_QUEUE_SIZE`].
    pub fn new(device: Box<dyn VirtioDevice>) -> Result<Self, Error> {
        let max_sizes = device.queue_max_sizes();
        let mut queues = Vec::with_capacity(max_sizes.len());
        for &max_size in max_sizes {
            queues.push(Queue::new(max_size)?);
        }
        Ok(Self {
            device,
            queues,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            unsupported_driver_features: false,
            queue_sel: 0,
            interrupt_status: AtomicU32::new(0),
            activated: false,
        })
    }

    /// Returns a shared reference to the underlying virtio device.
    #[inline]
    pub fn device(&self) -> &dyn VirtioDevice {
        self.device.as_ref()
    }

    /// Returns a mutable reference to the underlying virtio device.
    #[inline]
    pub fn device_mut(&mut self) -> &mut dyn VirtioDevice {
        self.device.as_mut()
    }

    /// Returns the current device status bitfield.
    #[inline]
    pub fn status(&self) -> u32 {
        self.status
    }

    /// Returns the feature bitmask negotiated by the driver.
    #[inline]
    pub fn negotiated_features(&self) -> u64 {
        self.driver_features
    }

    /// Returns the current `InterruptStatus` bitfield.
    #[inline]
    pub fn interrupt_status(&self) -> u32 {
        self.interrupt_status.load(Ordering::Acquire)
    }

    /// Returns the transport's virtqueues.
    #[inline]
    pub fn queues(&self) -> &[Queue] {
        &self.queues
    }

    /// Returns `true` if the device has reached `DRIVER_OK` and is neither failed nor needing
    /// reset.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.activated
    }

    fn offered_features(&self) -> u64 {
        (self.device.features() & !UNSUPPORTED_TRANSPORT_FEATURES) | VIRTIO_F_VERSION_1
    }

    fn selected_queue(&self) -> Option<&Queue> {
        usize::try_from(self.queue_sel)
            .ok()
            .and_then(|idx| self.queues.get(idx))
    }

    fn selected_queue_mut(&mut self) -> Option<&mut Queue> {
        usize::try_from(self.queue_sel)
            .ok()
            .and_then(|idx| self.queues.get_mut(idx))
    }

    fn is_halted(&self) -> bool {
        (self.status & (STATUS_FAILED | STATUS_DEVICE_NEEDS_RESET)) != 0
    }

    fn can_configure_queues(&self) -> bool {
        !self.is_halted() && !self.activated && (self.status & STATUS_FEATURES_OK) != 0
    }

    /// Delivers a queue notification for `queue` if the device is active and the queue is ready.
    ///
    /// Applies the exact same checks and fault handling as a 4-byte guest write to
    /// [`REG_QUEUE_NOTIFY`]: an inactive device, out-of-range queue index, or unready queue is a
    /// no-op returning `false`; a device error or any faulted queue sets
    /// [`STATUS_DEVICE_NEEDS_RESET`], deactivates the device, signals a configuration change
    /// interrupt, and returns `false`.
    ///
    /// Returns `true` if the device stopped due to a per-call work budget while more ready work
    /// remains.
    pub fn notify_queue(&mut self, queue: usize, mem: &GuestMemory, irq: &dyn Interrupt) -> bool {
        if !self.activated {
            return false;
        }
        let is_ready = self.queues.get(queue).is_some_and(Queue::is_ready);
        if !is_ready {
            return false;
        }
        self.dispatch_device_event(mem, irq, |device, queues, mem, proxy| {
            device.queue_notify(queue, queues, mem, proxy)
        })
    }

    /// Delivers a host-side event to the device if it is currently active.
    ///
    /// Applies the same fault handling as a guest queue notification: a device error or any
    /// faulted queue sets [`STATUS_DEVICE_NEEDS_RESET`], deactivates the device, and signals a
    /// configuration change interrupt.
    ///
    /// Returns `true` if the device reported that budgeted work remains.
    pub fn host_event(&mut self, mem: &GuestMemory, irq: &dyn Interrupt) -> bool {
        self.dispatch_device_event(mem, irq, |device, queues, mem, proxy| {
            device.host_event(queues, mem, proxy)
        })
    }

    /// Advances any in-flight device chain without popping new ones; returns `true` if one remains.
    pub fn finish_pending(&mut self, mem: &GuestMemory, irq: &dyn Interrupt) -> bool {
        self.dispatch_device_event(mem, irq, |device, queues, mem, proxy| {
            device.finish_pending(queues, mem, proxy)
        })
    }

    fn dispatch_device_event<F>(&mut self, mem: &GuestMemory, irq: &dyn Interrupt, f: F) -> bool
    where
        F: FnOnce(
            &mut dyn VirtioDevice,
            &mut [Queue],
            &GuestMemory,
            &dyn Interrupt,
        ) -> Result<bool, Error>,
    {
        if !self.activated {
            return false;
        }
        let proxy = TransportInterrupt {
            status: &self.interrupt_status,
            inner: irq,
        };
        let res = f(self.device.as_mut(), &mut self.queues, mem, &proxy);
        if res.is_err() || self.queues.iter().any(Queue::is_faulted) {
            self.status |= STATUS_DEVICE_NEEDS_RESET;
            self.activated = false;
            proxy.signal_config_change();
            return false;
        }
        res.unwrap_or(false)
    }

    fn reset(&mut self) {
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.unsupported_driver_features = false;
        self.queue_sel = 0;
        self.interrupt_status.store(0, Ordering::Release);
        self.activated = false;
        for q in &mut self.queues {
            q.reset();
        }
        self.device.reset();
    }

    /// Handles a guest MMIO read of `data.len()` bytes at `offset`.
    ///
    /// Control registers below `0x100` are 32 bits wide; reads of any other width, reads from
    /// unassigned offsets, or reads from write-only registers fill `data` with zeros.
    pub fn read(&mut self, offset: u64, data: &mut [u8]) {
        if let Some(cfg_off) = offset.checked_sub(REG_CONFIG) {
            if !data.is_empty() {
                self.device.read_config(cfg_off, data);
            }
            return;
        }

        if data.len() != 4 {
            data.fill(0);
            return;
        }

        let val: u32 = match offset {
            REG_MAGIC_VALUE => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => self.device.device_type(),
            REG_VENDOR_ID => VIRTIO_MMIO_VENDOR_ID,
            REG_DEVICE_FEATURES => {
                let features = self.offered_features();
                match self.device_features_sel {
                    0 => features as u32,
                    1 => (features >> 32) as u32,
                    _ => 0,
                }
            }
            REG_QUEUE_NUM_MAX => self.selected_queue().map_or(0, |q| u32::from(q.max_size())),
            REG_QUEUE_READY => self.selected_queue().map_or(0, |q| u32::from(q.is_ready())),
            REG_INTERRUPT_STATUS => self.interrupt_status.load(Ordering::Acquire),
            REG_STATUS => self.status,
            REG_CONFIG_GENERATION => self.device.config_generation(),
            _ => 0,
        };

        data.copy_from_slice(&val.to_le_bytes());
    }

    /// Handles a guest MMIO write of `data` at `offset`.
    ///
    /// Control registers below `0x100` are 32 bits wide; writes of any other width, writes to
    /// unassigned or read-only offsets, and writes outside the valid state machine are ignored or
    /// transition the device to [`STATUS_FAILED`].
    ///
    /// A write to [`REG_QUEUE_NOTIFY`] services the queue once and drops what
    /// [`Self::notify_queue`] returns: a caller that must finish work left over a device's
    /// budget calls `notify_queue` itself.
    pub fn write(&mut self, offset: u64, data: &[u8], mem: &GuestMemory, irq: &dyn Interrupt) {
        if let Some(cfg_off) = offset.checked_sub(REG_CONFIG) {
            if !self.is_halted() && !data.is_empty() {
                self.device.write_config(cfg_off, data);
            }
            return;
        }

        let Ok(bytes) = <[u8; 4]>::try_from(data) else {
            return;
        };
        let val = u32::from_le_bytes(bytes);

        if offset == REG_STATUS && val == 0 {
            self.reset();
            return;
        }

        if offset == REG_INTERRUPT_ACK {
            self.interrupt_status
                .fetch_and(!(val & INTERRUPT_MASK), Ordering::AcqRel);
            return;
        }

        if self.is_halted() {
            return;
        }

        match offset {
            REG_DEVICE_FEATURES_SEL => {
                self.device_features_sel = val;
            }
            REG_DRIVER_FEATURES_SEL => {
                if (self.status & STATUS_DRIVER) != 0 && (self.status & STATUS_FEATURES_OK) == 0 {
                    self.driver_features_sel = val;
                }
            }
            REG_DRIVER_FEATURES => {
                if (self.status & STATUS_DRIVER) != 0 && (self.status & STATUS_FEATURES_OK) == 0 {
                    match self.driver_features_sel {
                        0 => {
                            self.driver_features =
                                (self.driver_features & !0xffff_ffff) | u64::from(val);
                        }
                        1 => {
                            self.driver_features =
                                (self.driver_features & 0xffff_ffff) | (u64::from(val) << 32);
                        }
                        _ => {
                            if val != 0 {
                                self.unsupported_driver_features = true;
                            }
                        }
                    }
                }
            }
            REG_QUEUE_SEL => {
                self.queue_sel = val;
            }
            REG_QUEUE_NUM => {
                if self.can_configure_queues()
                    && let Some(q) = self.selected_queue_mut()
                {
                    q.set_size(val);
                }
            }
            REG_QUEUE_DESC_LOW => {
                if self.can_configure_queues()
                    && let Some(q) = self.selected_queue_mut()
                {
                    q.set_desc_low(val);
                }
            }
            REG_QUEUE_DESC_HIGH => {
                if self.can_configure_queues()
                    && let Some(q) = self.selected_queue_mut()
                {
                    q.set_desc_high(val);
                }
            }
            REG_QUEUE_DRIVER_LOW => {
                if self.can_configure_queues()
                    && let Some(q) = self.selected_queue_mut()
                {
                    q.set_avail_low(val);
                }
            }
            REG_QUEUE_DRIVER_HIGH => {
                if self.can_configure_queues()
                    && let Some(q) = self.selected_queue_mut()
                {
                    q.set_avail_high(val);
                }
            }
            REG_QUEUE_DEVICE_LOW => {
                if self.can_configure_queues()
                    && let Some(q) = self.selected_queue_mut()
                {
                    q.set_used_low(val);
                }
            }
            REG_QUEUE_DEVICE_HIGH => {
                if self.can_configure_queues()
                    && let Some(q) = self.selected_queue_mut()
                {
                    q.set_used_high(val);
                }
            }
            REG_QUEUE_READY => match val {
                0 => {
                    if self.can_configure_queues()
                        && let Some(q) = self.selected_queue_mut()
                    {
                        q.reset();
                    }
                }
                1 => {
                    if self.can_configure_queues()
                        && let Some(q) = self.selected_queue_mut()
                        && !q.is_ready()
                    {
                        let _ = q.try_set_ready(mem);
                    }
                }
                _ => {}
            },
            REG_QUEUE_NOTIFY => {
                if let Ok(q_idx) = usize::try_from(val) {
                    let _ = self.notify_queue(q_idx, mem, irq);
                }
            }
            REG_STATUS => {
                self.write_status(val);
            }
            _ => {}
        }
    }

    fn write_status(&mut self, val: u32) {
        if (val & STATUS_FAILED) != 0 {
            self.status |= STATUS_FAILED;
            self.activated = false;
            return;
        }
        if (val & !VALID_DRIVER_STATUS_BITS) != 0 || (val & self.status) != self.status {
            self.status |= STATUS_FAILED;
            self.activated = false;
            return;
        }
        let added = val & !self.status;
        if added == 0 {
            return;
        }

        match (self.status, added) {
            (0, STATUS_ACKNOWLEDGE) => {
                self.status = STATUS_ACKNOWLEDGE;
            }
            (STATUS_ACKNOWLEDGE, STATUS_DRIVER) => {
                self.status |= STATUS_DRIVER;
            }
            (s, STATUS_FEATURES_OK) if s == (STATUS_ACKNOWLEDGE | STATUS_DRIVER) => {
                let offered = self.offered_features();
                let accepted_version_1 = (self.driver_features & VIRTIO_F_VERSION_1) != 0;
                let only_offered =
                    !self.unsupported_driver_features && (self.driver_features & !offered) == 0;
                if accepted_version_1 && only_offered {
                    self.status |= STATUS_FEATURES_OK;
                }
            }
            (s, STATUS_DRIVER_OK)
                if s == (STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK) =>
            {
                if !self.queues.is_empty() && !self.queues.iter().any(Queue::is_ready) {
                    self.status |= STATUS_FAILED;
                    return;
                }
                if self.device.activate(self.driver_features).is_ok() {
                    self.status |= STATUS_DRIVER_OK;
                    self.activated = true;
                } else {
                    self.status |= STATUS_FAILED;
                }
            }
            _ => {
                self.status |= STATUS_FAILED;
                self.activated = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

    use crate::mem::GuestAddress;

    const RAM_BASE: u64 = 0x1000_0000;
    const RAM_SIZE: usize = 64 * 1024;

    struct NoopIrq {
        used: AtomicUsize,
        config: AtomicUsize,
    }

    impl NoopIrq {
        fn new() -> Self {
            Self {
                used: AtomicUsize::new(0),
                config: AtomicUsize::new(0),
            }
        }
    }

    impl Interrupt for NoopIrq {
        fn signal_used_queue(&self) {
            self.used.fetch_add(1, Ordering::Relaxed);
        }

        fn signal_config_change(&self) {
            self.config.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct FuzzDevice {
        max_sizes: Vec<u16>,
        config: [u8; 32],
        popped_chains: usize,
    }

    impl FuzzDevice {
        fn new(max_sizes: Vec<u16>) -> Self {
            Self {
                max_sizes,
                config: [0; 32],
                popped_chains: 0,
            }
        }
    }

    impl VirtioDevice for FuzzDevice {
        fn device_type(&self) -> u32 {
            0x2a
        }

        fn features(&self) -> u64 {
            // Include unsupported transport bits to verify the transport strips them.
            0x5 | VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_RING_F_EVENT_IDX
        }

        fn queue_max_sizes(&self) -> &[u16] {
            &self.max_sizes
        }

        fn read_config(&self, offset: u64, data: &mut [u8]) {
            for (i, dst) in data.iter_mut().enumerate() {
                let idx = offset
                    .checked_add(i as u64)
                    .and_then(|v| usize::try_from(v).ok());
                *dst = idx
                    .and_then(|pos| self.config.get(pos).copied())
                    .unwrap_or(0);
            }
        }

        fn write_config(&mut self, offset: u64, data: &[u8]) {
            for (i, &src) in data.iter().enumerate() {
                if let Some(slot) = offset
                    .checked_add(i as u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .and_then(|pos| self.config.get_mut(pos))
                {
                    *slot = src;
                }
            }
        }

        fn activate(&mut self, _features: u64) -> Result<(), Error> {
            Ok(())
        }

        fn queue_notify(
            &mut self,
            queue: usize,
            queues: &mut [Queue],
            mem: &GuestMemory,
            irq: &dyn Interrupt,
        ) -> Result<bool, Error> {
            let Some(q) = queues.get_mut(queue) else {
                return Ok(false);
            };
            let q_size = usize::from(q.size());
            let mut pushed = false;
            while let Some(chain) = q.pop(mem, 4096, 4096)? {
                assert!(
                    chain.readable.capacity() <= q_size,
                    "readable vec capacity {} exceeded queue size {q_size}",
                    chain.readable.capacity()
                );
                assert!(
                    chain.writable.capacity() <= q_size,
                    "writable vec capacity {} exceeded queue size {q_size}",
                    chain.writable.capacity()
                );
                assert!(chain.readable.len() + chain.writable.len() <= q_size);
                self.popped_chains += 1;
                q.push_used(mem, chain.head, 0)?;
                pushed = true;
            }
            if pushed && q.needs_notification(mem)? {
                irq.signal_used_queue();
            }
            Ok(false)
        }

        fn reset(&mut self) {
            self.config.fill(0);
        }
    }

    struct Lcg(u64);

    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn next_u32(&mut self) -> u32 {
            (self.next_u64() >> 32) as u32
        }
    }

    fn make_mem() -> GuestMemory {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(RAM_SIZE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        host.release_region(region.id).expect("release_region");
        GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("GuestMemory::new")
    }

    fn write_u32(
        transport: &mut MmioTransport,
        offset: u64,
        val: u32,
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) {
        transport.write(offset, &val.to_le_bytes(), mem, irq);
    }

    fn read_u32(transport: &mut MmioTransport, offset: u64) -> u32 {
        let mut buf = [0u8; 4];
        transport.read(offset, &mut buf);
        u32::from_le_bytes(buf)
    }

    #[test]
    fn transport_strips_unsupported_features_and_adds_version_1() {
        let mem = make_mem();
        let irq = NoopIrq::new();
        let mut t = MmioTransport::new(Box::new(FuzzDevice::new(vec![16]))).expect("new");

        write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 0, &mem, &irq);
        let low = read_u32(&mut t, REG_DEVICE_FEATURES);
        assert_eq!(low, 0x5);

        write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 1, &mem, &irq);
        let high = read_u32(&mut t, REG_DEVICE_FEATURES);
        assert_eq!(high, 1);

        write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 2, &mem, &irq);
        assert_eq!(read_u32(&mut t, REG_DEVICE_FEATURES), 0);
    }

    #[test]
    fn host_event_runs_only_when_active_and_faults_like_queue_notify() {
        struct HostEventDevice {
            max_sizes: [u16; 1],
            calls: usize,
            fail_next: bool,
        }

        impl VirtioDevice for HostEventDevice {
            fn device_type(&self) -> u32 {
                0x2b
            }

            fn features(&self) -> u64 {
                0
            }

            fn queue_max_sizes(&self) -> &[u16] {
                &self.max_sizes
            }

            fn read_config(&self, _offset: u64, data: &mut [u8]) {
                data.fill(0);
            }

            fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

            fn activate(&mut self, _features: u64) -> Result<(), Error> {
                Ok(())
            }

            fn queue_notify(
                &mut self,
                _queue: usize,
                _queues: &mut [Queue],
                _mem: &GuestMemory,
                _irq: &dyn Interrupt,
            ) -> Result<bool, Error> {
                Ok(false)
            }

            fn host_event(
                &mut self,
                _queues: &mut [Queue],
                _mem: &GuestMemory,
                irq: &dyn Interrupt,
            ) -> Result<bool, Error> {
                self.calls += 1;
                if self.fail_next {
                    return Err(Error::Device("host_event fault"));
                }
                irq.signal_used_queue();
                Ok(false)
            }

            fn reset(&mut self) {
                self.fail_next = false;
            }
        }

        let mem = make_mem();
        let irq = NoopIrq::new();
        let dev = HostEventDevice {
            max_sizes: [16],
            calls: 0,
            fail_next: false,
        };
        let mut t = MmioTransport::new(Box::new(dev)).expect("new");

        // Inactive: host_event is a no-op.
        t.host_event(&mem, &irq);
        assert_eq!(irq.used.load(Ordering::Relaxed), 0);
        assert_eq!(t.interrupt_status(), 0);

        // Activate device.
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
        write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_NUM, 16, &mem, &irq);
        let desc = RAM_BASE + 0x1000;
        let avail = RAM_BASE + 0x2000;
        let used = RAM_BASE + 0x3000;
        write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32, &mem, &irq);
        write_u32(
            &mut t,
            REG_QUEUE_DRIVER_HIGH,
            (avail >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32, &mem, &irq);
        write_u32(
            &mut t,
            REG_QUEUE_DEVICE_HIGH,
            (used >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_QUEUE_READY, 1, &mem, &irq);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            &mem,
            &irq,
        );

        // Active: host_event delivers and updates InterruptStatus.
        t.host_event(&mem, &irq);
        assert_eq!(irq.used.load(Ordering::Relaxed), 1);
        assert_eq!(t.interrupt_status(), INTERRUPT_VRING);

        // Fault during host_event sets DEVICE_NEEDS_RESET, deactivates, and raises config IRQ.
        let mut t2 = MmioTransport::new(Box::new(HostEventDevice {
            max_sizes: [16],
            calls: 0,
            fail_next: true,
        }))
        .expect("new");
        write_u32(&mut t2, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
        write_u32(
            &mut t2,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER,
            &mem,
            &irq,
        );
        write_u32(&mut t2, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
        write_u32(&mut t2, REG_DRIVER_FEATURES, 1, &mem, &irq);
        write_u32(
            &mut t2,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            &mem,
            &irq,
        );
        write_u32(&mut t2, REG_QUEUE_SEL, 0, &mem, &irq);
        write_u32(&mut t2, REG_QUEUE_NUM, 16, &mem, &irq);
        write_u32(&mut t2, REG_QUEUE_DESC_LOW, desc as u32, &mem, &irq);
        write_u32(
            &mut t2,
            REG_QUEUE_DESC_HIGH,
            (desc >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t2, REG_QUEUE_DRIVER_LOW, avail as u32, &mem, &irq);
        write_u32(
            &mut t2,
            REG_QUEUE_DRIVER_HIGH,
            (avail >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t2, REG_QUEUE_DEVICE_LOW, used as u32, &mem, &irq);
        write_u32(
            &mut t2,
            REG_QUEUE_DEVICE_HIGH,
            (used >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t2, REG_QUEUE_READY, 1, &mem, &irq);
        write_u32(
            &mut t2,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            &mem,
            &irq,
        );

        let before_cfg = irq.config.load(Ordering::Relaxed);
        t2.host_event(&mem, &irq);
        assert!(!t2.is_active());
        assert_ne!(t2.status() & STATUS_DEVICE_NEEDS_RESET, 0);
        assert_ne!(t2.interrupt_status() & INTERRUPT_CONFIG, 0);
        assert_eq!(irq.config.load(Ordering::Relaxed), before_cfg + 1);

        // Subsequent host_event while halted is ignored.
        assert!(!t2.host_event(&mem, &irq));
        assert_eq!(irq.config.load(Ordering::Relaxed), before_cfg + 1);
    }

    #[test]
    fn notify_queue_enforces_rules_and_propagates_more_work() {
        struct BudgetDevice {
            max_sizes: [u16; 2],
            more: bool,
            fail: bool,
            notified: Vec<usize>,
        }

        impl VirtioDevice for BudgetDevice {
            fn device_type(&self) -> u32 {
                0x2c
            }

            fn features(&self) -> u64 {
                0
            }

            fn queue_max_sizes(&self) -> &[u16] {
                &self.max_sizes
            }

            fn read_config(&self, _offset: u64, data: &mut [u8]) {
                data.fill(0);
            }

            fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

            fn activate(&mut self, _features: u64) -> Result<(), Error> {
                Ok(())
            }

            fn queue_notify(
                &mut self,
                queue: usize,
                _queues: &mut [Queue],
                _mem: &GuestMemory,
                irq: &dyn Interrupt,
            ) -> Result<bool, Error> {
                self.notified.push(queue);
                if self.fail {
                    return Err(Error::Device("notify fault"));
                }
                irq.signal_used_queue();
                Ok(self.more)
            }

            fn reset(&mut self) {
                self.fail = false;
            }
        }

        let mem = make_mem();
        let irq = NoopIrq::new();
        let mut t = MmioTransport::new(Box::new(BudgetDevice {
            max_sizes: [16, 16],
            more: true,
            fail: false,
            notified: Vec::new(),
        }))
        .expect("new");

        // Inactive: notify_queue is a no-op returning false.
        assert!(!t.notify_queue(0, &mem, &irq));
        assert_eq!(irq.used.load(Ordering::Relaxed), 0);

        // Bring up with only queue 0 ready (queue 1 left unready).
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
        write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            &mem,
            &irq,
        );
        let desc = RAM_BASE + 0x1000;
        let avail = RAM_BASE + 0x2000;
        let used = RAM_BASE + 0x3000;
        write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_NUM, 16, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32, &mem, &irq);
        write_u32(
            &mut t,
            REG_QUEUE_DRIVER_HIGH,
            (avail >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32, &mem, &irq);
        write_u32(
            &mut t,
            REG_QUEUE_DEVICE_HIGH,
            (used >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_QUEUE_READY, 1, &mem, &irq);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            &mem,
            &irq,
        );

        // Unready queue 1 and out-of-range queue 2 return false without calling device.
        assert!(!t.notify_queue(1, &mem, &irq));
        assert!(!t.notify_queue(2, &mem, &irq));
        assert_eq!(irq.used.load(Ordering::Relaxed), 0);

        // Ready queue 0 runs and returns more = true.
        assert!(t.notify_queue(0, &mem, &irq));
        assert_eq!(irq.used.load(Ordering::Relaxed), 1);

        // Faulting device returns false, sets DEVICE_NEEDS_RESET, deactivates, and raises config IRQ.
        let mut t_fail = MmioTransport::new(Box::new(BudgetDevice {
            max_sizes: [16, 16],
            more: true,
            fail: true,
            notified: Vec::new(),
        }))
        .expect("new");
        write_u32(&mut t_fail, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
        write_u32(
            &mut t_fail,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER,
            &mem,
            &irq,
        );
        write_u32(&mut t_fail, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
        write_u32(&mut t_fail, REG_DRIVER_FEATURES, 1, &mem, &irq);
        write_u32(
            &mut t_fail,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            &mem,
            &irq,
        );
        write_u32(&mut t_fail, REG_QUEUE_SEL, 0, &mem, &irq);
        write_u32(&mut t_fail, REG_QUEUE_NUM, 16, &mem, &irq);
        write_u32(&mut t_fail, REG_QUEUE_DESC_LOW, desc as u32, &mem, &irq);
        write_u32(
            &mut t_fail,
            REG_QUEUE_DESC_HIGH,
            (desc >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t_fail, REG_QUEUE_DRIVER_LOW, avail as u32, &mem, &irq);
        write_u32(
            &mut t_fail,
            REG_QUEUE_DRIVER_HIGH,
            (avail >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t_fail, REG_QUEUE_DEVICE_LOW, used as u32, &mem, &irq);
        write_u32(
            &mut t_fail,
            REG_QUEUE_DEVICE_HIGH,
            (used >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t_fail, REG_QUEUE_READY, 1, &mem, &irq);
        write_u32(
            &mut t_fail,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            &mem,
            &irq,
        );
        let cfg_before = irq.config.load(Ordering::Relaxed);
        assert!(!t_fail.notify_queue(0, &mem, &irq));
        assert!(!t_fail.is_active());
        assert_ne!(t_fail.status() & STATUS_DEVICE_NEEDS_RESET, 0);
        assert_eq!(irq.config.load(Ordering::Relaxed), cfg_before + 1);
    }

    #[test]
    fn random_register_writes_and_queue_contents_never_panic_or_exceed_bounds() {
        let mem = make_mem();
        let irq = NoopIrq::new();
        let mut t = MmioTransport::new(Box::new(FuzzDevice::new(vec![16, 32]))).expect("new");
        let mut rng = Lcg(0x5eed_cafe_1234_5678);

        let reg_offsets: [u64; 22] = [
            REG_MAGIC_VALUE,
            REG_VERSION,
            REG_DEVICE_ID,
            REG_VENDOR_ID,
            REG_DEVICE_FEATURES,
            REG_DEVICE_FEATURES_SEL,
            REG_DRIVER_FEATURES,
            REG_DRIVER_FEATURES_SEL,
            REG_QUEUE_SEL,
            REG_QUEUE_NUM_MAX,
            REG_QUEUE_NUM,
            REG_QUEUE_READY,
            REG_QUEUE_NOTIFY,
            REG_INTERRUPT_STATUS,
            REG_INTERRUPT_ACK,
            REG_STATUS,
            REG_QUEUE_DESC_LOW,
            REG_QUEUE_DESC_HIGH,
            REG_QUEUE_DRIVER_LOW,
            REG_QUEUE_DRIVER_HIGH,
            REG_QUEUE_DEVICE_LOW,
            REG_QUEUE_DEVICE_HIGH,
        ];

        const DESC_BASE: u64 = RAM_BASE + 0x1000;
        const AVAIL_BASE: u64 = RAM_BASE + 0x2000;
        const USED_BASE: u64 = RAM_BASE + 0x3000;
        const BUF_BASE: u64 = RAM_BASE + 0x4000;

        for step in 0..200_000u32 {
            // Periodically drive a valid bring-up so the random mutations also hit live queues.
            if step.is_multiple_of(1000) {
                write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
                write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
                write_u32(
                    &mut t,
                    REG_STATUS,
                    STATUS_ACKNOWLEDGE | STATUS_DRIVER,
                    &mem,
                    &irq,
                );
                write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 0, &mem, &irq);
                write_u32(&mut t, REG_DRIVER_FEATURES, 0x1, &mem, &irq);
                write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
                write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
                write_u32(
                    &mut t,
                    REG_STATUS,
                    STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
                    &mem,
                    &irq,
                );
                write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
                write_u32(&mut t, REG_QUEUE_NUM, 16, &mem, &irq);
                write_u32(&mut t, REG_QUEUE_DESC_LOW, DESC_BASE as u32, &mem, &irq);
                write_u32(
                    &mut t,
                    REG_QUEUE_DESC_HIGH,
                    (DESC_BASE >> 32) as u32,
                    &mem,
                    &irq,
                );
                write_u32(&mut t, REG_QUEUE_DRIVER_LOW, AVAIL_BASE as u32, &mem, &irq);
                write_u32(
                    &mut t,
                    REG_QUEUE_DRIVER_HIGH,
                    (AVAIL_BASE >> 32) as u32,
                    &mem,
                    &irq,
                );
                write_u32(&mut t, REG_QUEUE_DEVICE_LOW, USED_BASE as u32, &mem, &irq);
                write_u32(
                    &mut t,
                    REG_QUEUE_DEVICE_HIGH,
                    (USED_BASE >> 32) as u32,
                    &mem,
                    &irq,
                );
                write_u32(&mut t, REG_QUEUE_READY, 1, &mem, &irq);
                write_u32(
                    &mut t,
                    REG_STATUS,
                    STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
                    &mem,
                    &irq,
                );
                // Reset avail.idx in guest RAM to 0 after device reset.
                mem.store_u16(GuestAddress(AVAIL_BASE + 2), 0, Ordering::Release)
                    .expect("reset avail.idx");
            }

            let mode = rng.next_u32() % 10;
            match mode {
                0..=3 => {
                    // Mutate queue descriptors and avail ring with a mix of valid and wild values.
                    let desc_idx = u64::from(rng.next_u32() % 16);
                    let addr = if (rng.next_u32() & 1) == 0 {
                        BUF_BASE + u64::from(rng.next_u32() % 4096)
                    } else {
                        rng.next_u64()
                    };
                    let len = if (rng.next_u32() & 1) == 0 {
                        1 + (rng.next_u32() % 256)
                    } else {
                        rng.next_u32()
                    };
                    let flags = (rng.next_u32() & 0x7) as u16;
                    let next = (rng.next_u32() % 20) as u16;
                    let mut raw = [0u8; 16];
                    raw[0..8].copy_from_slice(&addr.to_le_bytes());
                    raw[8..12].copy_from_slice(&len.to_le_bytes());
                    raw[12..14].copy_from_slice(&flags.to_le_bytes());
                    raw[14..16].copy_from_slice(&next.to_le_bytes());
                    mem.write(GuestAddress(DESC_BASE + desc_idx * 16), &raw)
                        .expect("write desc");

                    let slot = u64::from(rng.next_u32() % 16);
                    mem.store_u16(
                        GuestAddress(AVAIL_BASE + 4 + slot * 2),
                        (rng.next_u32() % 20) as u16,
                        Ordering::Relaxed,
                    )
                    .expect("write avail ring");
                    let cur = mem
                        .load_u16(GuestAddress(AVAIL_BASE + 2), Ordering::Relaxed)
                        .expect("load avail idx");
                    let delta = if rng.next_u32().is_multiple_of(8) {
                        (rng.next_u32() & 0xffff) as u16
                    } else {
                        1
                    };
                    mem.store_u16(
                        GuestAddress(AVAIL_BASE + 2),
                        cur.wrapping_add(delta),
                        Ordering::Release,
                    )
                    .expect("store avail idx");
                    write_u32(&mut t, REG_QUEUE_NOTIFY, rng.next_u32() % 3, &mem, &irq);
                }
                4..=6 => {
                    // Structured register write with random value and width.
                    let off = reg_offsets[(rng.next_u32() as usize) % reg_offsets.len()];
                    let val = rng.next_u64().to_le_bytes();
                    let width = if rng.next_u32().is_multiple_of(4) {
                        (rng.next_u32() as usize) % 9
                    } else {
                        4
                    };
                    t.write(off, &val[..width], &mem, &irq);
                }
                7..=8 => {
                    // Completely arbitrary offset (including unassigned and config space).
                    let off = u64::from(rng.next_u32() % 0x140);
                    let width = (rng.next_u32() as usize) % 9;
                    let val = rng.next_u64().to_le_bytes();
                    t.write(off, &val[..width], &mem, &irq);
                }
                _ => {
                    // Arbitrary read across control registers, unassigned holes, and config space.
                    let off = u64::from(rng.next_u32() % 0x140);
                    let width = (rng.next_u32() as usize) % 9;
                    let mut buf = [0xaau8; 8];
                    t.read(off, &mut buf[..width]);
                }
            }
        }
    }
}
