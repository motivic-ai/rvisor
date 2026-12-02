//! Virtio console device (virtio 1.2, section 5.3; device ID 3).
//!
//! Single-port console without multiport or emergency-write features. Queue 0 carries host-to-guest
//! receive bytes and queue 1 carries guest-to-host transmit bytes. Both directions are bounded by
//! fixed-capacity byte rings allocated at construction and a fixed scratch buffer.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::device::{Interrupt, VirtioDevice};
use crate::error::Error;
use crate::mem::GuestMemory;
use crate::queue::{DescriptorChain, Queue};

/// Virtio device type ID for a console device (`VIRTIO_ID_CONSOLE`).
pub const VIRTIO_ID_CONSOLE: u32 = 3;

/// Receive virtqueue index (`receiveq`, host to guest).
pub const RX_QUEUE: usize = 0;

/// Transmit virtqueue index (`transmitq`, guest to host).
pub const TX_QUEUE: usize = 1;

/// Maximum queue size for console virtqueues (and fixed size of the transmit queue).
pub const QUEUE_MAX_SIZE: u16 = 256;

/// Default receive virtqueue size (16 entries).
pub const DEFAULT_INPUT_QUEUE_SIZE: u16 = 16;

/// Maximum total byte length accepted in a single console descriptor chain (1 MiB).
pub const MAX_CHAIN_BYTES: u64 = 1024 * 1024;

/// Size of the fixed scratch buffer used when copying between guest RAM and the byte rings.
pub const SCRATCH_SIZE: usize = 4096;

struct ByteRing {
    buf: Box<[u8]>,
    head: usize,
    len: usize,
}

impl ByteRing {
    fn new(capacity: usize) -> Option<Self> {
        if capacity == 0 {
            return None;
        }
        Some(Self {
            buf: vec![0u8; capacity].into_boxed_slice(),
            head: 0,
            len: 0,
        })
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.len == self.buf.len()
    }

    #[inline]
    fn free(&self) -> usize {
        self.buf.len().saturating_sub(self.len)
    }

    fn push(&mut self, src: &[u8]) -> usize {
        let cap = self.buf.len();
        let n = src.len().min(self.free());
        if n == 0 {
            return 0;
        }
        let tail_room = cap.saturating_sub(self.head);
        let tail = if self.len < tail_room {
            self.head + self.len
        } else {
            self.len.saturating_sub(tail_room)
        };
        let first = n.min(cap.saturating_sub(tail));
        if let (Some(dst), Some(s)) = (self.buf.get_mut(tail..tail + first), src.get(..first)) {
            dst.copy_from_slice(s);
        }
        let second = n.saturating_sub(first);
        if second > 0
            && let (Some(dst), Some(s)) = (self.buf.get_mut(..second), src.get(first..n))
        {
            dst.copy_from_slice(s);
        }
        self.len += n;
        n
    }

    fn peek(&self, dst: &mut [u8]) -> usize {
        let cap = self.buf.len();
        let n = dst.len().min(self.len);
        if n == 0 {
            return 0;
        }
        let first = n.min(cap.saturating_sub(self.head));
        if let (Some(s), Some(d)) = (
            self.buf.get(self.head..self.head + first),
            dst.get_mut(..first),
        ) {
            d.copy_from_slice(s);
        }
        let second = n.saturating_sub(first);
        if second > 0
            && let (Some(s), Some(d)) = (self.buf.get(..second), dst.get_mut(first..n))
        {
            d.copy_from_slice(s);
        }
        n
    }

    fn consume(&mut self, count: usize) {
        let n = count.min(self.len);
        if n == 0 {
            return;
        }
        let cap = self.buf.len();
        let tail_room = cap.saturating_sub(self.head);
        self.head = if n < tail_room {
            self.head + n
        } else {
            n.saturating_sub(tail_room)
        };
        self.len = self.len.saturating_sub(n);
    }

    fn pop(&mut self, dst: &mut [u8]) -> usize {
        let n = self.peek(dst);
        self.consume(n);
        n
    }
}

struct ConsoleRings {
    output: ByteRing,
    input: ByteRing,
}

fn lock_rings(rings: &Mutex<ConsoleRings>) -> MutexGuard<'_, ConsoleRings> {
    rings
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Host-side handle to a [`Console`] device's output and input rings.
///
/// Operations never block. After calling [`Self::read_output`] or [`Self::write_input`], call
/// [`crate::MmioTransport::host_event`] so an active device can resume stalled transmit or
/// deliver queued receive bytes.
#[derive(Clone)]
pub struct ConsoleHandle {
    rings: Arc<Mutex<ConsoleRings>>,
}

impl ConsoleHandle {
    /// Copies up to `buf.len()` bytes transmitted by the guest into `buf`, in FIFO order, and
    /// returns the number of bytes read.
    pub fn read_output(&self, buf: &mut [u8]) -> usize {
        lock_rings(&self.rings).output.pop(buf)
    }

    /// Queues bytes for delivery to the guest receive queue and returns how many bytes were
    /// accepted without blocking.
    pub fn write_input(&self, bytes: &[u8]) -> usize {
        lock_rings(&self.rings).input.push(bytes)
    }

    /// Returns the number of guest-transmitted bytes currently buffered in the output ring.
    pub fn output_len(&self) -> usize {
        lock_rings(&self.rings).output.len()
    }

    /// Returns the fixed byte capacity of the output ring.
    pub fn output_capacity(&self) -> usize {
        lock_rings(&self.rings).output.capacity()
    }

    /// Returns the number of host-queued bytes currently buffered in the input ring.
    pub fn input_len(&self) -> usize {
        lock_rings(&self.rings).input.len()
    }

    /// Returns the fixed byte capacity of the input ring.
    pub fn input_capacity(&self) -> usize {
        lock_rings(&self.rings).input.capacity()
    }
}

struct PendingTx {
    chain: DescriptorChain,
    buf_index: usize,
    buf_offset: u32,
}

/// Virtio console device (device type 3, single port).
pub struct Console {
    queue_max_sizes: [u16; 2],
    rings: Arc<Mutex<ConsoleRings>>,
    pending_tx: Option<PendingTx>,
    scratch: Box<[u8]>,
}

impl Console {
    /// Creates a new virtio console device and its host-side handle.
    ///
    /// Both `output_capacity` (guest to host) and `input_capacity` (host to guest) must be
    /// non-zero, and `input_queue_size` must be a power of two in `2..=QUEUE_MAX_SIZE`.
    pub fn new(
        output_capacity: usize,
        input_capacity: usize,
        input_queue_size: u16,
    ) -> Result<(Self, ConsoleHandle), Error> {
        if input_queue_size < 2
            || !input_queue_size.is_power_of_two()
            || input_queue_size > QUEUE_MAX_SIZE
        {
            return Err(Error::Device(
                "console input_queue_size must be a power of two in 2..=256",
            ));
        }
        let output = ByteRing::new(output_capacity)
            .ok_or(Error::Device("console output capacity must be non-zero"))?;
        let input = ByteRing::new(input_capacity)
            .ok_or(Error::Device("console input capacity must be non-zero"))?;
        let rings = Arc::new(Mutex::new(ConsoleRings { output, input }));
        let handle = ConsoleHandle {
            rings: Arc::clone(&rings),
        };
        let device = Self {
            queue_max_sizes: [input_queue_size, QUEUE_MAX_SIZE],
            rings,
            pending_tx: None,
            scratch: vec![0u8; SCRATCH_SIZE].into_boxed_slice(),
        };
        Ok((device, handle))
    }

    /// Pops at most `queue.size()` chains; without `VIRTIO_RING_F_EVENT_IDX` or
    /// `VIRTQ_USED_F_NO_NOTIFY`, later chains notify and `size` pops cover earlier ones.
    fn process_rx(
        &mut self,
        queue: &mut Queue,
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        if !queue.is_ready() {
            return Ok(false);
        }
        let mut pushed = false;
        let max_pops = usize::from(queue.size());
        let mut popped = 0usize;
        let mut hit_budget = false;
        loop {
            if popped >= max_pops {
                hit_budget = true;
                break;
            }
            if lock_rings(&self.rings).input.is_empty() {
                break;
            }
            // Limit readable bytes to 0 so any readable descriptor on receiveq is rejected.
            let Some(chain) = queue.pop(mem, 0, MAX_CHAIN_BYTES)? else {
                break;
            };
            popped += 1;
            if !chain.readable.is_empty() {
                return Err(Error::Device("console receive chain has readable buffers"));
            }
            let mut written_total: u32 = 0;
            'chain: for buf in &chain.writable {
                let mut buf_offset: u32 = 0;
                while buf_offset < buf.len {
                    let remaining = buf.len - buf_offset;
                    let max_take = usize::try_from(remaining)
                        .unwrap_or(usize::MAX)
                        .min(self.scratch.len());
                    let take = {
                        let rings = lock_rings(&self.rings);
                        let Some(dst) = self.scratch.get_mut(..max_take) else {
                            return Err(Error::Device("console scratch slice out of bounds"));
                        };
                        rings.input.peek(dst)
                    };
                    if take == 0 {
                        break 'chain;
                    }
                    let dst_addr = buf.addr.checked_add(u64::from(buf_offset)).ok_or(
                        Error::AddressOverflow {
                            addr: buf.addr.0,
                            len: u64::from(buf_offset),
                        },
                    )?;
                    let Some(src) = self.scratch.get(..take) else {
                        return Err(Error::Device("console scratch slice out of bounds"));
                    };
                    mem.write(dst_addr, src)?;
                    // Consume only after the guest memory write succeeds.
                    lock_rings(&self.rings).input.consume(take);
                    let take_u32 = u32::try_from(take)
                        .map_err(|_| Error::Device("console receive chunk overflow"))?;
                    buf_offset = buf_offset
                        .checked_add(take_u32)
                        .ok_or(Error::Device("console receive offset overflow"))?;
                    written_total = written_total
                        .checked_add(take_u32)
                        .ok_or(Error::Device("console receive length overflow"))?;
                }
            }
            queue.push_used(mem, chain.head, written_total)?;
            pushed = true;
        }
        if pushed && queue.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        let more =
            hit_budget && !lock_rings(&self.rings).input.is_empty() && queue.has_available(mem)?;
        Ok(more)
    }

    /// Finishes any pending chain then pops at most `queue.size()` chains; without
    /// `VIRTIO_RING_F_EVENT_IDX` or `VIRTQ_USED_F_NO_NOTIFY`, later chains notify and prior ones fit.
    fn process_tx(
        &mut self,
        queue: &mut Queue,
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        if !queue.is_ready() {
            return Ok(false);
        }
        let mut pushed = false;
        let max_pops = usize::from(queue.size());
        let mut popped = 0;
        let mut hit_budget = false;
        loop {
            if self.pending_tx.is_none() {
                if popped >= max_pops {
                    hit_budget = true;
                    break;
                }
                // Stop popping new chains once the output ring is full.
                if lock_rings(&self.rings).output.is_full() {
                    break;
                }
                // Limit writable bytes to 0 so any writable descriptor on transmitq is rejected.
                let Some(chain) = queue.pop(mem, MAX_CHAIN_BYTES, 0)? else {
                    break;
                };
                popped += 1;
                if !chain.writable.is_empty() {
                    return Err(Error::Device("console transmit chain has writable buffers"));
                }
                self.pending_tx = Some(PendingTx {
                    chain,
                    buf_index: 0,
                    buf_offset: 0,
                });
            }

            let completed = {
                let Some(pending) = self.pending_tx.as_mut() else {
                    break;
                };
                drain_pending_tx(pending, &self.rings, mem, &mut self.scratch)?
            };

            if completed {
                if let Some(pending) = self.pending_tx.take() {
                    queue.push_used(mem, pending.chain.head, 0)?;
                    pushed = true;
                }
            } else {
                break;
            }
        }
        if pushed && queue.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        let more =
            hit_budget && !lock_rings(&self.rings).output.is_full() && queue.has_available(mem)?;
        Ok(more)
    }
}

fn drain_pending_tx(
    pending: &mut PendingTx,
    rings: &Mutex<ConsoleRings>,
    mem: &GuestMemory,
    scratch: &mut [u8],
) -> Result<bool, Error> {
    while let Some(buf) = pending.chain.readable.get(pending.buf_index) {
        let remaining = buf.len.saturating_sub(pending.buf_offset);
        if remaining == 0 {
            pending.buf_index += 1;
            pending.buf_offset = 0;
            continue;
        }
        let free = lock_rings(rings).output.free();
        if free == 0 {
            return Ok(false);
        }
        let chunk_len = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(free)
            .min(scratch.len());
        let src_addr =
            buf.addr
                .checked_add(u64::from(pending.buf_offset))
                .ok_or(Error::AddressOverflow {
                    addr: buf.addr.0,
                    len: u64::from(pending.buf_offset),
                })?;
        let Some(dst_slice) = scratch.get_mut(..chunk_len) else {
            return Err(Error::Device("console scratch slice out of bounds"));
        };
        mem.read(src_addr, dst_slice)?;
        let written = lock_rings(rings).output.push(dst_slice);
        let written_u32 =
            u32::try_from(written).map_err(|_| Error::Device("console transmit chunk overflow"))?;
        pending.buf_offset = pending
            .buf_offset
            .checked_add(written_u32)
            .ok_or(Error::Device("console transmit offset overflow"))?;
        if pending.buf_offset >= buf.len {
            pending.buf_index += 1;
            pending.buf_offset = 0;
        }
        if written < chunk_len {
            return Ok(false);
        }
    }
    Ok(true)
}

impl VirtioDevice for Console {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_max_sizes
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
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        let Some(q) = queues.get_mut(queue) else {
            return Ok(false);
        };
        match queue {
            RX_QUEUE => self.process_rx(q, mem, irq),
            TX_QUEUE => self.process_tx(q, mem, irq),
            _ => Ok(false),
        }
    }

    fn host_event(
        &mut self,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        let mut more = false;
        if let Some(rx) = queues.get_mut(RX_QUEUE) {
            more |= self.process_rx(rx, mem, irq)?;
        }
        if let Some(tx) = queues.get_mut(TX_QUEUE) {
            more |= self.process_tx(tx, mem, irq)?;
        }
        Ok(more)
    }

    fn finish_pending(
        &mut self,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        let Some(tx) = queues.get_mut(TX_QUEUE) else {
            return Ok(false);
        };
        if !tx.is_ready() {
            return Ok(false);
        }
        let Some(pending) = self.pending_tx.as_mut() else {
            return Ok(false);
        };
        if drain_pending_tx(pending, &self.rings, mem, &mut self.scratch)? {
            if let Some(pending) = self.pending_tx.take() {
                tx.push_used(mem, pending.chain.head, 0)?;
                if tx.needs_notification(mem)? {
                    irq.signal_used_queue();
                }
            }
            Ok(false)
        } else {
            Ok(true)
        }
    }

    fn has_in_flight(&self) -> bool {
        self.pending_tx.is_some()
    }

    fn reset(&mut self) {
        // Drop any stalled chain progress; keep bytes already buffered in both rings.
        self.pending_tx = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Barrier;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

    use crate::mem::GuestAddress;
    use crate::mmio::{
        MmioTransport, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH,
        REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH,
        REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_NUM_MAX, REG_QUEUE_READY,
        REG_QUEUE_SEL, REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DEVICE_NEEDS_RESET, STATUS_DRIVER,
        STATUS_DRIVER_OK, STATUS_FEATURES_OK,
    };
    use crate::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};

    fn assert_clone_send<T: Clone + Send>() {}

    #[test]
    fn handle_is_clone_and_send() {
        assert_clone_send::<ConsoleHandle>();
    }

    #[test]
    fn byte_ring_rejects_zero_capacity_and_handles_wraparound() {
        assert!(ByteRing::new(0).is_none());

        let mut ring = ByteRing::new(5).expect("ring");
        assert_eq!(ring.capacity(), 5);
        assert_eq!(ring.len(), 0);
        assert!(ring.is_empty());
        assert!(!ring.is_full());
        assert_eq!(ring.free(), 5);

        assert_eq!(ring.push(b"abc"), 3);
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.free(), 2);

        let mut out = [0u8; 2];
        assert_eq!(ring.peek(&mut out), 2);
        assert_eq!(&out, b"ab");
        assert_eq!(ring.len(), 3);
        ring.consume(2);
        assert_eq!(ring.len(), 1);

        // Push across wrap boundary (head=2, len=1 -> tail=3; write 4 bytes: slots 3,4,0,1).
        assert_eq!(ring.push(b"defgh"), 4);
        assert!(ring.is_full());
        assert_eq!(ring.push(b"z"), 0);

        let mut all = [0u8; 8];
        assert_eq!(ring.pop(&mut all), 5);
        assert_eq!(&all[..5], b"cdefg");
        assert!(ring.is_empty());

        // Repeated wraparound cycles with prime-sized chunks preserve byte order.
        let mut produced = Vec::new();
        let mut consumed = Vec::new();
        for round in 0u8..40 {
            let chunk = [round, round.wrapping_add(1), round.wrapping_add(2)];
            let n = ring.push(&chunk);
            produced.extend_from_slice(&chunk[..n]);
            let mut tmp = [0u8; 2];
            let m = ring.pop(&mut tmp);
            consumed.extend_from_slice(&tmp[..m]);
        }
        let mut drain = [0u8; 8];
        let rem = ring.pop(&mut drain);
        consumed.extend_from_slice(&drain[..rem]);
        assert_eq!(produced, consumed);
    }

    #[test]
    fn console_new_rejects_zero_capacities_and_invalid_input_queue_size() {
        assert!(Console::new(0, 16, DEFAULT_INPUT_QUEUE_SIZE).is_err());
        assert!(Console::new(16, 0, DEFAULT_INPUT_QUEUE_SIZE).is_err());
        assert!(Console::new(0, 0, DEFAULT_INPUT_QUEUE_SIZE).is_err());
        assert!(Console::new(1, 1, DEFAULT_INPUT_QUEUE_SIZE).is_ok());

        for bad in [0u16, 1, 3, 5, 15, 17, 255, 257, 512, u16::MAX] {
            let err = Console::new(16, 16, bad)
                .err()
                .expect("invalid input_queue_size must be refused");
            assert!(
                err.to_string().contains("input_queue_size"),
                "error for {bad} must name input_queue_size, got: {err}"
            );
        }

        for good in [2u16, 4, 8, 16, 32, 64, 128, 256] {
            let (dev, _) = Console::new(16, 16, good).expect("valid input_queue_size");
            assert_eq!(dev.queue_max_sizes(), &[good, QUEUE_MAX_SIZE]);
        }
    }

    #[test]
    fn wrong_direction_buffers_fault_and_reset_keeps_ring_contents() {
        struct CountIrq(AtomicUsize);
        impl Interrupt for CountIrq {
            fn signal_used_queue(&self) {}
            fn signal_config_change(&self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        const RAM_BASE: u64 = 0x1000_0000;
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(64 * 1024).expect("alloc");
        let ram = GuestRam::map(&registry, region.id).expect("map");
        host.release_region(region.id).expect("release");
        let mem = GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("mem");
        let irq = CountIrq(AtomicUsize::new(0));

        let (console, handle) = Console::new(8, 8, DEFAULT_INPUT_QUEUE_SIZE).expect("console");
        let mut t = MmioTransport::new(Box::new(console)).expect("transport");

        let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
            t.write(off, &v.to_le_bytes(), &mem, &irq);
        };
        let setup = |t: &mut MmioTransport| {
            write_u32(t, REG_STATUS, 0);
            write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE);
            write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
            write_u32(t, REG_DRIVER_FEATURES_SEL, 1);
            write_u32(t, REG_DRIVER_FEATURES, 1);
            write_u32(
                t,
                REG_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            );
            for (q_idx, base_off) in [(0u32, 0x1000u64), (1u32, 0x4000u64)] {
                let desc = RAM_BASE + base_off;
                let avail = desc + 0x1000;
                let used = desc + 0x2000;
                mem.write(GuestAddress(avail), &[0u8; 64]).expect("avail");
                mem.write(GuestAddress(used), &[0u8; 128]).expect("used");
                write_u32(t, REG_QUEUE_SEL, q_idx);
                write_u32(t, REG_QUEUE_NUM, 8);
                write_u32(t, REG_QUEUE_DESC_LOW, desc as u32);
                write_u32(t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
                write_u32(t, REG_QUEUE_DRIVER_LOW, avail as u32);
                write_u32(t, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
                write_u32(t, REG_QUEUE_DEVICE_LOW, used as u32);
                write_u32(t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
                write_u32(t, REG_QUEUE_READY, 1);
            }
            write_u32(
                t,
                REG_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            );
        };
        let write_desc = |desc_base: u64, idx: u16, addr: u64, len: u32, flags: u16| {
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&len.to_le_bytes());
            raw[12..14].copy_from_slice(&flags.to_le_bytes());
            mem.write(GuestAddress(desc_base + u64::from(idx) * 16), &raw)
                .expect("desc");
        };

        setup(&mut t);
        // Partially stall TX with 12 bytes into 8-byte output ring, and queue 3 input bytes.
        let data_addr = RAM_BASE + 0x8000;
        mem.write(GuestAddress(data_addr), b"0123456789ab")
            .expect("tx data");
        write_desc(RAM_BASE + 0x4000, 0, data_addr, 12, 0);
        mem.store_u16(GuestAddress(RAM_BASE + 0x5000 + 4), 0, Ordering::Relaxed)
            .expect("ring");
        mem.store_u16(GuestAddress(RAM_BASE + 0x5000 + 2), 1, Ordering::Release)
            .expect("idx");
        write_u32(&mut t, REG_QUEUE_NOTIFY, 1);
        assert_eq!(handle.output_len(), 8);
        assert_eq!(handle.write_input(b"xyz"), 3);

        // Reset drops the pending TX chain (last 4 bytes) but preserves the 8 output and 3 input bytes.
        write_u32(&mut t, REG_STATUS, 0);
        let mut out = [0u8; 16];
        assert_eq!(handle.read_output(&mut out), 8);
        assert_eq!(&out[..8], b"01234567");
        assert_eq!(handle.input_len(), 3);

        // Re-activate and submit writable buffer on TX -> DEVICE_NEEDS_RESET.
        setup(&mut t);
        write_desc(RAM_BASE + 0x4000, 0, data_addr, 4, VIRTQ_DESC_F_WRITE);
        mem.store_u16(GuestAddress(RAM_BASE + 0x5000 + 4), 0, Ordering::Relaxed)
            .expect("ring");
        mem.store_u16(GuestAddress(RAM_BASE + 0x5000 + 2), 1, Ordering::Release)
            .expect("idx");
        write_u32(&mut t, REG_QUEUE_NOTIFY, 1);
        assert_ne!(t.status() & STATUS_DEVICE_NEEDS_RESET, 0);
        assert!(!t.is_active());

        // Re-activate and submit readable buffer on RX while input bytes are waiting -> DEVICE_NEEDS_RESET.
        setup(&mut t);
        write_desc(RAM_BASE + 0x1000, 0, data_addr, 4, 0);
        mem.store_u16(GuestAddress(RAM_BASE + 0x2000 + 4), 0, Ordering::Relaxed)
            .expect("ring");
        mem.store_u16(GuestAddress(RAM_BASE + 0x2000 + 2), 1, Ordering::Release)
            .expect("idx");
        write_u32(&mut t, REG_QUEUE_NOTIFY, 0);
        assert_ne!(t.status() & STATUS_DEVICE_NEEDS_RESET, 0);
        assert!(!t.is_active());
        // Queued input bytes were not lost on the RX device error.
        assert_eq!(handle.input_len(), 3);
    }

    #[test]
    fn console_receive_has_no_gap_when_input_arrives_mid_chain() {
        struct NoopIrq;
        impl Interrupt for NoopIrq {
            fn signal_used_queue(&self) {}
            fn signal_config_change(&self) {}
        }

        struct WriterGuard {
            stop: Arc<AtomicBool>,
            handle: Option<thread::JoinHandle<()>>,
        }
        impl Drop for WriterGuard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }

        const RAM_BASE: u64 = 0x1000_0000;
        const Q_SIZE: u16 = 16;
        const DESC_BASE: u64 = RAM_BASE + 0x1000;
        const AVAIL_BASE: u64 = RAM_BASE + 0x2000;
        const USED_BASE: u64 = RAM_BASE + 0x3000;
        const TX_DESC: u64 = RAM_BASE + 0x4000;
        const TX_AVAIL: u64 = RAM_BASE + 0x5000;
        const TX_USED: u64 = RAM_BASE + 0x6000;
        const BUF_BASE: u64 = RAM_BASE + 0x8000;
        const DESCS_PER_CHAIN: usize = 8;
        const DESC_LEN: usize = 8;
        const CHAIN_BYTES: usize = DESCS_PER_CHAIN * DESC_LEN;
        const TOTAL_BYTES: usize = 32_768;
        const SENTINEL: u8 = 0xff;

        let seq_byte = |i: usize| -> u8 { (i % 251) as u8 };

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(64 * 1024).expect("alloc");
        let ram = GuestRam::map(&registry, region.id).expect("map");
        host.release_region(region.id).expect("release");
        let mem = GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("mem");
        let irq = NoopIrq;

        let (console, handle) = Console::new(64, 1, DEFAULT_INPUT_QUEUE_SIZE).expect("console");
        let mut t = MmioTransport::new(Box::new(console)).expect("transport");
        let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
            t.write(off, &v.to_le_bytes(), &mem, &irq);
        };
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE);
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1);
        write_u32(&mut t, REG_DRIVER_FEATURES, 1);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        for (q_idx, desc, avail, used) in [
            (0u32, DESC_BASE, AVAIL_BASE, USED_BASE),
            (1u32, TX_DESC, TX_AVAIL, TX_USED),
        ] {
            write_u32(&mut t, REG_QUEUE_SEL, q_idx);
            write_u32(&mut t, REG_QUEUE_NUM, u32::from(Q_SIZE));
            write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32);
            write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32);
            write_u32(&mut t, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32);
            write_u32(&mut t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_READY, 1);
        }
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        // Build one RX chain of DESCS_PER_CHAIN small descriptors at non-contiguous addresses.
        for i in 0..DESCS_PER_CHAIN {
            let addr = BUF_BASE + (i as u64) * 64;
            let mut flags = VIRTQ_DESC_F_WRITE;
            let next = if i + 1 < DESCS_PER_CHAIN {
                flags |= VIRTQ_DESC_F_NEXT;
                (i + 1) as u16
            } else {
                0
            };
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&(DESC_LEN as u32).to_le_bytes());
            raw[12..14].copy_from_slice(&flags.to_le_bytes());
            raw[14..16].copy_from_slice(&next.to_le_bytes());
            mem.write(GuestAddress(DESC_BASE + (i as u64) * 16), &raw)
                .expect("desc");
        }

        let stop = Arc::new(AtomicBool::new(false));
        let start = Arc::new(Barrier::new(2));
        let stop_writer = Arc::clone(&stop);
        let start_writer = Arc::clone(&start);
        let writer_handle = handle.clone();
        let writer = thread::spawn(move || {
            start_writer.wait();
            for i in 0..TOTAL_BYTES {
                let b = [seq_byte(i)];
                while !stop_writer.load(Ordering::Acquire) {
                    if writer_handle.write_input(&b) == 1 {
                        break;
                    }
                    thread::yield_now();
                }
                if stop_writer.load(Ordering::Acquire) {
                    break;
                }
            }
        });
        let _guard = WriterGuard {
            stop: Arc::clone(&stop),
            handle: Some(writer),
        };

        start.wait();
        let mut next_avail: u16 = 0;
        let mut last_used: u16 = 0;
        let mut received: usize = 0;
        let deadline = Instant::now() + Duration::from_secs(10);

        while received < TOTAL_BYTES {
            assert!(
                Instant::now() < deadline,
                "timed out after receiving {received}/{TOTAL_BYTES} bytes"
            );
            for i in 0..DESCS_PER_CHAIN {
                let addr = BUF_BASE + (i as u64) * 64;
                mem.write(GuestAddress(addr), &[SENTINEL; DESC_LEN])
                    .expect("sentinel");
            }
            let slot = u64::from(next_avail & (Q_SIZE - 1));
            mem.store_u16(
                GuestAddress(AVAIL_BASE + 4 + slot * 2),
                0,
                Ordering::Relaxed,
            )
            .expect("avail ring");
            next_avail = next_avail.wrapping_add(1);
            mem.store_u16(GuestAddress(AVAIL_BASE + 2), next_avail, Ordering::Release)
                .expect("avail idx");

            loop {
                t.host_event(&mem, &irq);
                let used_idx = mem
                    .load_u16(GuestAddress(USED_BASE + 2), Ordering::Acquire)
                    .expect("used idx");
                if used_idx != last_used {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for RX completion at {received}/{TOTAL_BYTES}"
                );
                thread::yield_now();
            }

            let used_slot = u64::from(last_used & (Q_SIZE - 1));
            let elem = USED_BASE + 4 + used_slot * 8;
            let head = mem
                .load_u32(GuestAddress(elem), Ordering::Relaxed)
                .expect("used id") as u16;
            let used_len = mem
                .load_u32(GuestAddress(elem + 4), Ordering::Relaxed)
                .expect("used len") as usize;
            last_used = last_used.wrapping_add(1);

            assert_eq!(head, 0);
            assert!(used_len > 0 && used_len <= CHAIN_BYTES);

            // Read exactly `used_len` bytes linearly from the start of the chain.
            let mut rem = used_len;
            for i in 0..DESCS_PER_CHAIN {
                if rem == 0 {
                    break;
                }
                let take = rem.min(DESC_LEN);
                let mut buf = [0u8; DESC_LEN];
                mem.read(GuestAddress(BUF_BASE + (i as u64) * 64), &mut buf[..take])
                    .expect("read rx");
                for &b in &buf[..take] {
                    let expected = seq_byte(received);
                    assert_eq!(
                        b, expected,
                        "RX byte mismatch at stream index {received} (chain used_len={used_len}, desc={i})"
                    );
                    received += 1;
                }
                rem -= take;
            }
        }
        assert_eq!(received, TOTAL_BYTES);
    }

    #[test]
    fn console_process_tx_is_bounded_by_queue_size() {
        struct CountIrq(AtomicUsize);
        impl Interrupt for CountIrq {
            fn signal_used_queue(&self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
            fn signal_config_change(&self) {}
        }

        struct GuestGuard {
            stop: Arc<AtomicBool>,
            handle: Option<thread::JoinHandle<()>>,
        }
        impl Drop for GuestGuard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }

        const RAM_BASE: u64 = 0x1000_0000;
        const Q_SIZE: u16 = 16;
        const RX_DESC: u64 = RAM_BASE + 0x1000;
        const RX_AVAIL: u64 = RAM_BASE + 0x2000;
        const RX_USED: u64 = RAM_BASE + 0x3000;
        const TX_DESC: u64 = RAM_BASE + 0x4000;
        const TX_AVAIL: u64 = RAM_BASE + 0x5000;
        const TX_USED: u64 = RAM_BASE + 0x6000;
        const BUF_BASE: u64 = RAM_BASE + 0x8000;
        const MAX_PUBLISH: u16 = 1024;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(64 * 1024).expect("alloc");
        let ram = GuestRam::map(&registry, region.id).expect("map");
        host.release_region(region.id).expect("release");
        let mem =
            Arc::new(GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("mem"));
        let irq = CountIrq(AtomicUsize::new(0));

        let (console, handle) = Console::new(4096, 64, DEFAULT_INPUT_QUEUE_SIZE).expect("console");
        let mut t = MmioTransport::new(Box::new(console)).expect("transport");
        let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
            t.write(off, &v.to_le_bytes(), &mem, &irq);
        };
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE);
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1);
        write_u32(&mut t, REG_DRIVER_FEATURES, 1);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        for (q_idx, desc, avail, used) in [
            (0u32, RX_DESC, RX_AVAIL, RX_USED),
            (1u32, TX_DESC, TX_AVAIL, TX_USED),
        ] {
            write_u32(&mut t, REG_QUEUE_SEL, q_idx);
            write_u32(&mut t, REG_QUEUE_NUM, u32::from(Q_SIZE));
            write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32);
            write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32);
            write_u32(&mut t, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32);
            write_u32(&mut t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_READY, 1);
        }
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        for i in 0..Q_SIZE {
            let addr = BUF_BASE + u64::from(i);
            mem.write(GuestAddress(addr), &[(i as u8) + 1])
                .expect("tx byte");
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&1u32.to_le_bytes());
            mem.write(GuestAddress(TX_DESC + u64::from(i) * 16), &raw)
                .expect("desc");
            mem.store_u16(
                GuestAddress(TX_AVAIL + 4 + u64::from(i) * 2),
                i,
                Ordering::Relaxed,
            )
            .expect("avail ring");
        }
        mem.store_u16(GuestAddress(TX_AVAIL + 2), Q_SIZE, Ordering::Release)
            .expect("avail idx");

        let stop = Arc::new(AtomicBool::new(false));
        let start = Arc::new(Barrier::new(2));
        let mem_guest = Arc::clone(&mem);
        let stop_guest = Arc::clone(&stop);
        let start_guest = Arc::clone(&start);
        let guest = thread::spawn(move || {
            let mut next_avail = Q_SIZE;
            start_guest.wait();
            while !stop_guest.load(Ordering::Acquire) && next_avail < MAX_PUBLISH {
                let used_idx = mem_guest
                    .load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
                    .expect("used idx");
                if next_avail.wrapping_sub(used_idx) < Q_SIZE {
                    let slot = next_avail & (Q_SIZE - 1);
                    mem_guest
                        .store_u16(
                            GuestAddress(TX_AVAIL + 4 + u64::from(slot) * 2),
                            slot,
                            Ordering::Relaxed,
                        )
                        .expect("avail ring");
                    next_avail = next_avail.wrapping_add(1);
                    mem_guest
                        .store_u16(GuestAddress(TX_AVAIL + 2), next_avail, Ordering::Release)
                        .expect("avail idx");
                } else {
                    thread::yield_now();
                }
            }
        });
        let guard = GuestGuard {
            stop: Arc::clone(&stop),
            handle: Some(guest),
        };

        start.wait();
        let deadline = Instant::now() + Duration::from_secs(5);

        write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32);
        let used1 = mem
            .load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
            .expect("used1");
        assert_eq!(used1, Q_SIZE, "first call must pop at most Q_SIZE chains");
        assert_eq!(irq.0.load(Ordering::Acquire), 1);

        while mem
            .load_u16(GuestAddress(TX_AVAIL + 2), Ordering::Acquire)
            .expect("avail")
            == used1
        {
            assert!(
                Instant::now() < deadline,
                "guest did not publish more chains"
            );
            thread::yield_now();
        }

        write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32);
        let used2 = mem
            .load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
            .expect("used2");
        assert!(
            used2.wrapping_sub(used1) <= Q_SIZE,
            "second call popped {} > {Q_SIZE} chains",
            used2.wrapping_sub(used1)
        );
        assert_eq!(irq.0.load(Ordering::Acquire), 2);

        while mem
            .load_u16(GuestAddress(TX_AVAIL + 2), Ordering::Acquire)
            .expect("avail")
            == used2
        {
            assert!(Instant::now() < deadline, "guest did not refill ring");
            thread::yield_now();
        }

        drop(guard);

        let avail_final = mem
            .load_u16(GuestAddress(TX_AVAIL + 2), Ordering::Acquire)
            .expect("avail final");
        assert_ne!(avail_final, used2);
        assert!(avail_final.wrapping_sub(used2) <= Q_SIZE);

        write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32);
        let used_final = mem
            .load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
            .expect("used final");
        assert_eq!(
            used_final, avail_final,
            "next call must process remaining chains"
        );
        assert_eq!(irq.0.load(Ordering::Acquire), 3);

        let mut out = vec![0u8; usize::from(avail_final)];
        assert_eq!(handle.read_output(&mut out), out.len());
        for (i, &b) in out.iter().enumerate() {
            assert_eq!(b, ((i as u16 & (Q_SIZE - 1)) as u8) + 1);
        }

        // Finishing an already-pending TX chain does not count against the queue-size pop bound.
        const SMALL_Q: u16 = 4;
        mem.write(GuestAddress(RX_AVAIL), &[0u8; 64]).expect("clr");
        mem.write(GuestAddress(RX_USED), &[0u8; 128]).expect("clr");
        mem.write(GuestAddress(TX_AVAIL), &[0u8; 64]).expect("clr");
        mem.write(GuestAddress(TX_USED), &[0u8; 128]).expect("clr");
        let (console2, handle2) = Console::new(8, 8, DEFAULT_INPUT_QUEUE_SIZE).expect("console2");
        let mut t2 = MmioTransport::new(Box::new(console2)).expect("t2");
        let irq2 = CountIrq(AtomicUsize::new(0));
        let write_u32_2 = |t: &mut MmioTransport, off: u64, v: u32| {
            t.write(off, &v.to_le_bytes(), &mem, &irq2);
        };
        write_u32_2(&mut t2, REG_STATUS, STATUS_ACKNOWLEDGE);
        write_u32_2(&mut t2, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        write_u32_2(&mut t2, REG_DRIVER_FEATURES_SEL, 1);
        write_u32_2(&mut t2, REG_DRIVER_FEATURES, 1);
        write_u32_2(
            &mut t2,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        for (q_idx, desc, avail, used) in [
            (0u32, RX_DESC, RX_AVAIL, RX_USED),
            (1u32, TX_DESC, TX_AVAIL, TX_USED),
        ] {
            write_u32_2(&mut t2, REG_QUEUE_SEL, q_idx);
            write_u32_2(&mut t2, REG_QUEUE_NUM, u32::from(SMALL_Q));
            write_u32_2(&mut t2, REG_QUEUE_DESC_LOW, desc as u32);
            write_u32_2(&mut t2, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
            write_u32_2(&mut t2, REG_QUEUE_DRIVER_LOW, avail as u32);
            write_u32_2(&mut t2, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
            write_u32_2(&mut t2, REG_QUEUE_DEVICE_LOW, used as u32);
            write_u32_2(&mut t2, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
            write_u32_2(&mut t2, REG_QUEUE_READY, 1);
        }
        write_u32_2(
            &mut t2,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        let stall_addr = BUF_BASE + 0x100;
        mem.write(GuestAddress(stall_addr), b"0123456789ab")
            .expect("stall buf");
        let mut d0 = [0u8; 16];
        d0[0..8].copy_from_slice(&stall_addr.to_le_bytes());
        d0[8..12].copy_from_slice(&12u32.to_le_bytes());
        mem.write(GuestAddress(TX_DESC), &d0).expect("d0");
        for i in 1..SMALL_Q {
            let addr = BUF_BASE + 0x200 + u64::from(i);
            mem.write(GuestAddress(addr), &[b'A' + (i as u8) - 1])
                .expect("small buf");
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&1u32.to_le_bytes());
            mem.write(GuestAddress(TX_DESC + u64::from(i) * 16), &raw)
                .expect("d");
        }
        // Publish chain 0 alone first so it stalls with 4 bytes pending.
        mem.store_u16(GuestAddress(TX_AVAIL + 4), 0, Ordering::Relaxed)
            .expect("ring 0");
        mem.store_u16(GuestAddress(TX_AVAIL + 2), 1, Ordering::Release)
            .expect("avail 1");
        write_u32_2(&mut t2, REG_QUEUE_NOTIFY, TX_QUEUE as u32);
        assert_eq!(handle2.output_len(), 8);
        assert_eq!(
            mem.load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
                .expect("used"),
            0
        );

        // Drain the 8 bytes so finishing chain 0 (4 bytes) + SMALL_Q one-byte pops all fit.
        let mut first8 = [0u8; 8];
        assert_eq!(handle2.read_output(&mut first8), 8);
        assert_eq!(&first8, b"01234567");

        // Publish SMALL_Q new chains (avail.idx = 1 + SMALL_Q); process_tx completes chain 0
        // (advancing next_used to 1) before calling pop, so all SMALL_Q chains are valid to pop
        // in one host_event call only if the pending chain is not counted against the pop bound.
        let heads: [u16; 4] = [1, 2, 3, 1];
        for (i, &head) in heads.iter().enumerate() {
            let avail_pos = 1u16.wrapping_add(i as u16);
            let slot = avail_pos & (SMALL_Q - 1);
            mem.store_u16(
                GuestAddress(TX_AVAIL + 4 + u64::from(slot) * 2),
                head,
                Ordering::Relaxed,
            )
            .expect("ring");
        }
        mem.store_u16(GuestAddress(TX_AVAIL + 2), 1 + SMALL_Q, Ordering::Release)
            .expect("avail 1 + SMALL_Q");

        assert!(!t2.host_event(&mem, &irq2));
        let used_after_resume = mem
            .load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
            .expect("used resume");
        assert_eq!(
            used_after_resume,
            SMALL_Q + 1,
            "expected pending chain + all SMALL_Q pops, got {used_after_resume}"
        );
        let mut rest = [0u8; 8];
        assert_eq!(handle2.read_output(&mut rest), 8);
        assert_eq!(&rest, b"89abABCA");
    }

    #[test]
    fn console_process_rx_is_bounded_by_queue_size() {
        struct CountIrq(AtomicUsize);
        impl Interrupt for CountIrq {
            fn signal_used_queue(&self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
            fn signal_config_change(&self) {}
        }

        struct GuestGuard {
            stop: Arc<AtomicBool>,
            handle: Option<thread::JoinHandle<()>>,
        }
        impl Drop for GuestGuard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }

        const RAM_BASE: u64 = 0x1000_0000;
        const Q_SIZE: u16 = 16;
        const RX_DESC: u64 = RAM_BASE + 0x1000;
        const RX_AVAIL: u64 = RAM_BASE + 0x2000;
        const RX_USED: u64 = RAM_BASE + 0x3000;
        const TX_DESC: u64 = RAM_BASE + 0x4000;
        const TX_AVAIL: u64 = RAM_BASE + 0x5000;
        const TX_USED: u64 = RAM_BASE + 0x6000;
        const BUF_BASE: u64 = RAM_BASE + 0x8000;
        const MAX_PUBLISH: u16 = 1024;
        const IN_CAP: usize = 4096;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(64 * 1024).expect("alloc");
        let ram = GuestRam::map(&registry, region.id).expect("map");
        host.release_region(region.id).expect("release");
        let mem =
            Arc::new(GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("mem"));
        let irq = CountIrq(AtomicUsize::new(0));

        let (console, handle) =
            Console::new(64, IN_CAP, DEFAULT_INPUT_QUEUE_SIZE).expect("console");
        let input_data: Vec<u8> = (0..IN_CAP).map(|i| (i % 251) as u8).collect();
        assert_eq!(handle.write_input(&input_data), IN_CAP);

        let mut t = MmioTransport::new(Box::new(console)).expect("transport");
        let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
            t.write(off, &v.to_le_bytes(), &mem, &irq);
        };
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE);
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1);
        write_u32(&mut t, REG_DRIVER_FEATURES, 1);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        for (q_idx, desc, avail, used) in [
            (0u32, RX_DESC, RX_AVAIL, RX_USED),
            (1u32, TX_DESC, TX_AVAIL, TX_USED),
        ] {
            write_u32(&mut t, REG_QUEUE_SEL, q_idx);
            write_u32(&mut t, REG_QUEUE_NUM, u32::from(Q_SIZE));
            write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32);
            write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32);
            write_u32(&mut t, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32);
            write_u32(&mut t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_READY, 1);
        }
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        for i in 0..Q_SIZE {
            let addr = BUF_BASE + u64::from(i);
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&1u32.to_le_bytes());
            raw[12..14].copy_from_slice(&VIRTQ_DESC_F_WRITE.to_le_bytes());
            mem.write(GuestAddress(RX_DESC + u64::from(i) * 16), &raw)
                .expect("desc");
            mem.store_u16(
                GuestAddress(RX_AVAIL + 4 + u64::from(i) * 2),
                i,
                Ordering::Relaxed,
            )
            .expect("avail ring");
        }
        mem.store_u16(GuestAddress(RX_AVAIL + 2), Q_SIZE, Ordering::Release)
            .expect("avail idx");

        let stop = Arc::new(AtomicBool::new(false));
        let start = Arc::new(Barrier::new(2));
        let mem_guest = Arc::clone(&mem);
        let stop_guest = Arc::clone(&stop);
        let start_guest = Arc::clone(&start);
        let guest = thread::spawn(move || {
            let mut next_avail = Q_SIZE;
            start_guest.wait();
            while !stop_guest.load(Ordering::Acquire) && next_avail < MAX_PUBLISH {
                let used_idx = mem_guest
                    .load_u16(GuestAddress(RX_USED + 2), Ordering::Acquire)
                    .expect("used idx");
                if next_avail.wrapping_sub(used_idx) < Q_SIZE {
                    let slot = next_avail & (Q_SIZE - 1);
                    mem_guest
                        .store_u16(
                            GuestAddress(RX_AVAIL + 4 + u64::from(slot) * 2),
                            slot,
                            Ordering::Relaxed,
                        )
                        .expect("avail ring");
                    next_avail = next_avail.wrapping_add(1);
                    mem_guest
                        .store_u16(GuestAddress(RX_AVAIL + 2), next_avail, Ordering::Release)
                        .expect("avail idx");
                } else {
                    thread::yield_now();
                }
            }
        });
        let guard = GuestGuard {
            stop: Arc::clone(&stop),
            handle: Some(guest),
        };

        start.wait();
        let deadline = Instant::now() + Duration::from_secs(5);

        t.host_event(&mem, &irq);
        let used1 = mem
            .load_u16(GuestAddress(RX_USED + 2), Ordering::Acquire)
            .expect("used1");
        assert_eq!(used1, Q_SIZE, "first call must pop at most Q_SIZE chains");
        assert_eq!(irq.0.load(Ordering::Acquire), 1);

        while mem
            .load_u16(GuestAddress(RX_AVAIL + 2), Ordering::Acquire)
            .expect("avail")
            == used1
        {
            assert!(
                Instant::now() < deadline,
                "guest did not publish more RX chains"
            );
            thread::yield_now();
        }

        write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32);
        let used2 = mem
            .load_u16(GuestAddress(RX_USED + 2), Ordering::Acquire)
            .expect("used2");
        assert!(
            used2.wrapping_sub(used1) <= Q_SIZE,
            "second call popped {} > {Q_SIZE} chains",
            used2.wrapping_sub(used1)
        );
        assert_eq!(irq.0.load(Ordering::Acquire), 2);

        while mem
            .load_u16(GuestAddress(RX_AVAIL + 2), Ordering::Acquire)
            .expect("avail")
            == used2
        {
            assert!(Instant::now() < deadline, "guest did not refill RX ring");
            thread::yield_now();
        }

        drop(guard);

        let avail_final = mem
            .load_u16(GuestAddress(RX_AVAIL + 2), Ordering::Acquire)
            .expect("avail final");
        assert_ne!(avail_final, used2);
        assert!(avail_final.wrapping_sub(used2) <= Q_SIZE);

        write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32);
        let used_final = mem
            .load_u16(GuestAddress(RX_USED + 2), Ordering::Acquire)
            .expect("used final");
        assert_eq!(
            used_final, avail_final,
            "next call must process remaining RX chains"
        );
        assert_eq!(irq.0.load(Ordering::Acquire), 3);
        assert_eq!(handle.input_len(), IN_CAP - usize::from(avail_final));
    }

    fn assert_console_receive_stream(input_queue_size: u16) {
        struct CountIrq(AtomicUsize);
        impl Interrupt for CountIrq {
            fn signal_used_queue(&self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
            fn signal_config_change(&self) {}
        }

        const RAM_BASE: u64 = 0x1000_0000;
        const RX_DESC: u64 = RAM_BASE + 0x1000;
        const RX_AVAIL: u64 = RAM_BASE + 0x2000;
        const RX_USED: u64 = RAM_BASE + 0x3000;
        const TX_DESC: u64 = RAM_BASE + 0x4000;
        const TX_AVAIL: u64 = RAM_BASE + 0x5000;
        const TX_USED: u64 = RAM_BASE + 0x6000;
        const BUF_BASE: u64 = RAM_BASE + 0x8000;
        const PAGE_SIZE: usize = 4096;
        const TOTAL_BYTES: usize = 200 * 1024;
        const IN_CAP: usize = 12 * 1024;
        const CHUNK_SIZES: [usize; 6] = [1, 7, 513, PAGE_SIZE, 12 * 1024, 24 * 1024];

        let pattern_byte = |pos: usize| -> u8 {
            let word = (pos / 4) as u32;
            word.to_le_bytes()[pos % 4] ^ ((word >> 16) as u8).wrapping_mul(17)
        };

        let ram_size = 0x8000 + usize::from(input_queue_size) * PAGE_SIZE;
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(ram_size).expect("alloc");
        let ram = GuestRam::map(&registry, region.id).expect("map");
        host.release_region(region.id).expect("release");
        let mem = GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("mem");
        let irq = CountIrq(AtomicUsize::new(0));

        let (console, handle) = Console::new(64, IN_CAP, input_queue_size).expect("console");
        let mut t = MmioTransport::new(Box::new(console)).expect("transport");
        let read_u32 = |t: &mut MmioTransport, off: u64| -> u32 {
            let mut b = [0u8; 4];
            t.read(off, &mut b);
            u32::from_le_bytes(b)
        };
        let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
            t.write(off, &v.to_le_bytes(), &mem, &irq);
        };

        write_u32(&mut t, REG_QUEUE_SEL, RX_QUEUE as u32);
        assert_eq!(
            read_u32(&mut t, REG_QUEUE_NUM_MAX),
            u32::from(input_queue_size)
        );
        write_u32(&mut t, REG_QUEUE_SEL, TX_QUEUE as u32);
        assert_eq!(
            read_u32(&mut t, REG_QUEUE_NUM_MAX),
            u32::from(QUEUE_MAX_SIZE)
        );

        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE);
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1);
        write_u32(&mut t, REG_DRIVER_FEATURES, 1);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        for (q_idx, q_size, desc, avail, used) in [
            (
                RX_QUEUE as u32,
                input_queue_size,
                RX_DESC,
                RX_AVAIL,
                RX_USED,
            ),
            (TX_QUEUE as u32, QUEUE_MAX_SIZE, TX_DESC, TX_AVAIL, TX_USED),
        ] {
            write_u32(&mut t, REG_QUEUE_SEL, q_idx);
            write_u32(&mut t, REG_QUEUE_NUM, u32::from(q_size));
            write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32);
            write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32);
            write_u32(&mut t, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32);
            write_u32(&mut t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
            write_u32(&mut t, REG_QUEUE_READY, 1);
        }
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        let mask = input_queue_size - 1;
        for i in 0..input_queue_size {
            let addr = BUF_BASE + u64::from(i) * (PAGE_SIZE as u64);
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
            raw[12..14].copy_from_slice(&VIRTQ_DESC_F_WRITE.to_le_bytes());
            mem.write(GuestAddress(RX_DESC + u64::from(i) * 16), &raw)
                .expect("rx desc");
            mem.store_u16(
                GuestAddress(RX_AVAIL + 4 + u64::from(i) * 2),
                i,
                Ordering::Relaxed,
            )
            .expect("rx avail ring");
        }
        let mut next_avail = input_queue_size;
        mem.store_u16(GuestAddress(RX_AVAIL + 2), next_avail, Ordering::Release)
            .expect("rx avail idx");

        let mut last_used: u16 = 0;
        let mut sent: usize = 0;
        let mut received: usize = 0;
        let mut step: usize = 0;
        let mut send_buf = Vec::new();
        let mut page_buf = vec![0u8; PAGE_SIZE];
        let deadline = Instant::now() + Duration::from_secs(10);

        while received < TOTAL_BYTES {
            assert!(
                Instant::now() < deadline,
                "timed out at sent={sent}, received={received}/{TOTAL_BYTES} (q={input_queue_size})"
            );

            let mut progressed = false;
            if sent < TOTAL_BYTES {
                let want = CHUNK_SIZES[step % CHUNK_SIZES.len()].min(TOTAL_BYTES - sent);
                step += 1;
                send_buf.clear();
                send_buf.extend((sent..sent + want).map(pattern_byte));
                let written = handle.write_input(&send_buf);
                if written > 0 {
                    sent += written;
                    progressed = true;
                    t.host_event(&mem, &irq);
                }
            }

            let used_idx = mem
                .load_u16(GuestAddress(RX_USED + 2), Ordering::Acquire)
                .expect("rx used idx");
            let mut reposted = 0usize;
            while last_used != used_idx {
                let used_slot = u64::from(last_used & mask);
                let elem = RX_USED + 4 + used_slot * 8;
                let head = mem
                    .load_u32(GuestAddress(elem), Ordering::Relaxed)
                    .expect("used id") as u16;
                let used_len = mem
                    .load_u32(GuestAddress(elem + 4), Ordering::Relaxed)
                    .expect("used len") as usize;
                last_used = last_used.wrapping_add(1);

                assert!(head < input_queue_size, "bad RX head {head}");
                assert!(
                    used_len > 0 && used_len <= PAGE_SIZE,
                    "bad RX used_len {used_len}"
                );
                let addr = BUF_BASE + u64::from(head) * (PAGE_SIZE as u64);
                mem.read(GuestAddress(addr), &mut page_buf[..used_len])
                    .expect("read rx page");
                for &b in &page_buf[..used_len] {
                    let expected = pattern_byte(received);
                    assert_eq!(
                        b, expected,
                        "RX byte mismatch at offset {received} (q={input_queue_size}, head={head})"
                    );
                    received += 1;
                }
                mem.write(GuestAddress(addr), &[0xa5u8; 64])
                    .expect("overwrite sentinel");

                let avail_slot = u64::from(next_avail & mask);
                mem.store_u16(
                    GuestAddress(RX_AVAIL + 4 + avail_slot * 2),
                    head,
                    Ordering::Relaxed,
                )
                .expect("repost avail ring");
                next_avail = next_avail.wrapping_add(1);
                mem.store_u16(GuestAddress(RX_AVAIL + 2), next_avail, Ordering::Release)
                    .expect("repost avail idx");
                reposted += 1;
            }
            if reposted > 0 {
                progressed = true;
                write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32);
            }
            assert!(
                progressed,
                "stalled at sent={sent}, received={received}/{TOTAL_BYTES} (q={input_queue_size})"
            );
        }

        assert_eq!(sent, TOTAL_BYTES);
        assert_eq!(received, TOTAL_BYTES);
        assert_eq!(handle.input_len(), 0);
        assert!(irq.0.load(Ordering::Acquire) > 0);
    }

    #[test]
    fn console_receive_delivers_over_16_pages_at_default_queue_size() {
        assert_console_receive_stream(DEFAULT_INPUT_QUEUE_SIZE);
    }

    #[test]
    fn console_receive_delivers_over_16_pages_at_min_queue_size() {
        assert_console_receive_stream(2);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn halted_console_with_pending_tx_saves_and_restores_as_halted() {
        use crate::mmio::STATUS_FAILED;

        struct NoopIrq;
        impl Interrupt for NoopIrq {
            fn signal_used_queue(&self) {}
            fn signal_config_change(&self) {}
        }

        const RAM_BASE: u64 = 0x1000_0000;
        const RX_DESC: u64 = RAM_BASE + 0x1000;
        const RX_AVAIL: u64 = RAM_BASE + 0x2000;
        const RX_USED: u64 = RAM_BASE + 0x3000;
        const TX_DESC: u64 = RAM_BASE + 0x4000;
        const TX_AVAIL: u64 = RAM_BASE + 0x5000;
        const TX_USED: u64 = RAM_BASE + 0x6000;
        const DATA_ADDR: u64 = RAM_BASE + 0x8000;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(64 * 1024).expect("alloc");
        let ram = GuestRam::map(&registry, region.id).expect("map");
        host.release_region(region.id).expect("release");
        let mem = GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("mem");
        let irq = NoopIrq;

        let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
            t.write(off, &v.to_le_bytes(), &mem, &irq);
        };
        let write_desc = |desc_base: u64, idx: u16, addr: u64, len: u32, flags: u16| {
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&len.to_le_bytes());
            raw[12..14].copy_from_slice(&flags.to_le_bytes());
            mem.write(GuestAddress(desc_base + u64::from(idx) * 16), &raw)
                .expect("desc");
        };

        let make_stalled = || -> (MmioTransport, ConsoleHandle) {
            mem.write(GuestAddress(RX_AVAIL), &[0u8; 64])
                .expect("clear rx avail");
            mem.write(GuestAddress(RX_USED), &[0u8; 128])
                .expect("clear rx used");
            mem.write(GuestAddress(TX_AVAIL), &[0u8; 64])
                .expect("clear tx avail");
            mem.write(GuestAddress(TX_USED), &[0u8; 128])
                .expect("clear tx used");
            let (console, handle) = Console::new(8, 8, DEFAULT_INPUT_QUEUE_SIZE).expect("console");
            let mut t = MmioTransport::new(Box::new(console)).expect("transport");
            write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE);
            write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
            write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1);
            write_u32(&mut t, REG_DRIVER_FEATURES, 1);
            write_u32(
                &mut t,
                REG_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            );
            for (q_idx, desc, avail, used) in [
                (RX_QUEUE as u32, RX_DESC, RX_AVAIL, RX_USED),
                (TX_QUEUE as u32, TX_DESC, TX_AVAIL, TX_USED),
            ] {
                write_u32(&mut t, REG_QUEUE_SEL, q_idx);
                write_u32(&mut t, REG_QUEUE_NUM, 8);
                write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32);
                write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
                write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32);
                write_u32(&mut t, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
                write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32);
                write_u32(&mut t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
                write_u32(&mut t, REG_QUEUE_READY, 1);
            }
            write_u32(
                &mut t,
                REG_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            );
            // Stall a 12-byte TX chain into the 8-byte output ring so pending_tx is held.
            mem.write(GuestAddress(DATA_ADDR), b"0123456789ab")
                .expect("tx data");
            write_desc(TX_DESC, 0, DATA_ADDR, 12, 0);
            mem.store_u16(GuestAddress(TX_AVAIL + 4), 0, Ordering::Relaxed)
                .expect("tx avail ring");
            mem.store_u16(GuestAddress(TX_AVAIL + 2), 1, Ordering::Release)
                .expect("tx avail idx");
            write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32);
            assert_eq!(handle.output_len(), 8);
            assert!(t.device().has_in_flight());
            assert_eq!(t.queues()[TX_QUEUE].in_flight(), 1);
            assert_eq!(
                t.snapshot(),
                Err(Error::SnapshotMalformed(
                    "virtio device has in-flight chain"
                ))
            );
            (t, handle)
        };

        // Case 1: guest writes STATUS_FAILED while Console holds pending_tx.
        let (mut t_failed, _h_failed) = make_stalled();
        write_u32(&mut t_failed, REG_STATUS, STATUS_FAILED);
        assert!(!t_failed.is_active());
        assert_ne!(t_failed.status() & STATUS_FAILED, 0);
        let state_failed = t_failed
            .snapshot()
            .expect("FAILED console with pending_tx must save");
        let (c_restored, _h_restored) =
            Console::new(8, 8, DEFAULT_INPUT_QUEUE_SIZE).expect("fresh console");
        let mut restored = MmioTransport::new(Box::new(c_restored)).expect("fresh transport");
        restored
            .restore(&state_failed, &mem)
            .expect("restore FAILED console");
        assert!(!restored.is_active());
        assert_eq!(restored.status(), state_failed.status);
        assert_eq!(restored.queues()[TX_QUEUE].in_flight(), 1);
        assert!(!restored.device().has_in_flight());
        assert!(!restored.host_event(&mem, &irq));

        // Case 2: RX queue fault sets STATUS_DEVICE_NEEDS_RESET while Console holds pending_tx.
        let (mut t_fault, h_fault) = make_stalled();
        assert_eq!(h_fault.write_input(b"x"), 1);
        write_desc(RX_DESC, 0, DATA_ADDR, 4, 0);
        mem.store_u16(GuestAddress(RX_AVAIL + 4), 0, Ordering::Relaxed)
            .expect("rx avail ring");
        mem.store_u16(GuestAddress(RX_AVAIL + 2), 1, Ordering::Release)
            .expect("rx avail idx");
        assert!(!t_fault.host_event(&mem, &irq));
        assert!(!t_fault.is_active());
        assert_ne!(t_fault.status() & STATUS_DEVICE_NEEDS_RESET, 0);
        assert!(t_fault.queues()[RX_QUEUE].is_faulted());
        assert!(t_fault.device().has_in_flight());
        assert_eq!(t_fault.queues()[TX_QUEUE].in_flight(), 1);
        let state_fault = t_fault
            .snapshot()
            .expect("DEVICE_NEEDS_RESET console with pending_tx must save");
        let (c_restored2, _h_restored2) =
            Console::new(8, 8, DEFAULT_INPUT_QUEUE_SIZE).expect("fresh console 2");
        let mut restored2 = MmioTransport::new(Box::new(c_restored2)).expect("fresh transport 2");
        restored2
            .restore(&state_fault, &mem)
            .expect("restore DEVICE_NEEDS_RESET console");
        assert!(!restored2.is_active());
        assert_eq!(restored2.status(), state_fault.status);
        assert!(restored2.queues()[RX_QUEUE].is_faulted());
        assert_eq!(restored2.queues()[TX_QUEUE].in_flight(), 1);
        assert!(!restored2.device().has_in_flight());
        assert!(!restored2.host_event(&mem, &irq));
    }
}
