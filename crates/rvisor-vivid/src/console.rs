//! Virtio console device (virtio 1.2, section 5.3; device ID 3).
//!
//! Single-port console without multiport or emergency-write features. Queue 0 carries host-to-guest
//! receive bytes and queue 1 carries guest-to-host transmit bytes. Both directions are bounded by
//! fixed-capacity byte rings allocated at construction and a fixed scratch buffer.

use std::sync::{Arc, Mutex};

use crate::device::{Interrupt, VirtioDevice};
use crate::error::Error;
use crate::mem::GuestMemory;
use crate::output::lock_unpoison;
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
        lock_unpoison(&self.rings).output.pop(buf)
    }

    /// Queues bytes for delivery to the guest receive queue and returns how many bytes were
    /// accepted without blocking.
    pub fn write_input(&self, bytes: &[u8]) -> usize {
        lock_unpoison(&self.rings).input.push(bytes)
    }

    /// Returns the number of guest-transmitted bytes currently buffered in the output ring.
    pub fn output_len(&self) -> usize {
        lock_unpoison(&self.rings).output.len()
    }

    /// Returns the fixed byte capacity of the output ring.
    pub fn output_capacity(&self) -> usize {
        lock_unpoison(&self.rings).output.capacity()
    }

    /// Returns the number of host-queued bytes currently buffered in the input ring.
    pub fn input_len(&self) -> usize {
        lock_unpoison(&self.rings).input.len()
    }

    /// Returns the fixed byte capacity of the input ring.
    pub fn input_capacity(&self) -> usize {
        lock_unpoison(&self.rings).input.capacity()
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
            if lock_unpoison(&self.rings).input.is_empty() {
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
                        let rings = lock_unpoison(&self.rings);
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
                    lock_unpoison(&self.rings).input.consume(take);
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
        let more = hit_budget
            && !lock_unpoison(&self.rings).input.is_empty()
            && queue.has_available(mem)?;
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
                if lock_unpoison(&self.rings).output.is_full() {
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
        let more = hit_budget
            && !lock_unpoison(&self.rings).output.is_full()
            && queue.has_available(mem)?;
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
        let free = lock_unpoison(rings).output.free();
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
        let written = lock_unpoison(rings).output.push(dst_slice);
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
#[path = "console_test.rs"]
mod tests;
