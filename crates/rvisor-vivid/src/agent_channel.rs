//! Virtio console agent channel device (virtio 1.2, section 5.3; device ID 3).
//!
//! Single-port virtio console backed directly by a non-blocking Unix stream socket, with lossless
//! backpressure in both directions and fixed scratch buffers. Queue 0 (`receiveq`) carries
//! host-to-guest bytes and queue 1 (`transmitq`) carries guest-to-host bytes.

use core::sync::atomic::{AtomicBool, Ordering};
use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

use crate::output::lock_unpoison;

use crate::console::{
    DEFAULT_INPUT_QUEUE_SIZE, MAX_CHAIN_BYTES, QUEUE_MAX_SIZE, RX_QUEUE, SCRATCH_SIZE, TX_QUEUE,
    VIRTIO_ID_CONSOLE,
};
use crate::device::{Interrupt, VirtioDevice};
use crate::error::Error;
use crate::mem::GuestMemory;
use crate::queue::{DescriptorChain, Queue};

/// Configuration for the optional virtio-console agent channel (`/dev/hvc1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentChannelConfig {
    /// Receive virtqueue size (power of two in `2..=QUEUE_MAX_SIZE`).
    pub input_queue_size: u16,
}

impl Default for AgentChannelConfig {
    fn default() -> Self {
        Self {
            input_queue_size: DEFAULT_INPUT_QUEUE_SIZE,
        }
    }
}

impl AgentChannelConfig {
    pub(crate) fn validate(self) -> Result<(), Error> {
        if self.input_queue_size < 2
            || !self.input_queue_size.is_power_of_two()
            || self.input_queue_size > QUEUE_MAX_SIZE
        {
            return Err(Error::Device(
                "agent channel input_queue_size must be a power of two in 2..=256",
            ));
        }
        Ok(())
    }
}

pub(crate) struct AgentSocket {
    stream: Mutex<Arc<UnixStream>>,
    peer_read_eof: AtomicBool,
    peer_write_closed: AtomicBool,
    tx_pending: AtomicBool,
    rx_staged: AtomicBool,
}

impl AgentSocket {
    fn new(stream: UnixStream) -> Result<Self, Error> {
        stream
            .set_nonblocking(true)
            .map_err(|e| Error::Io(e.kind()))?;
        Ok(Self {
            stream: Mutex::new(Arc::new(stream)),
            peer_read_eof: AtomicBool::new(false),
            peer_write_closed: AtomicBool::new(false),
            tx_pending: AtomicBool::new(false),
            rx_staged: AtomicBool::new(false),
        })
    }

    #[inline]
    pub(crate) fn stream(&self) -> Arc<UnixStream> {
        Arc::clone(&lock_unpoison(&self.stream))
    }

    #[inline]
    pub(crate) fn shutdown(&self) {
        let _ = self.stream().shutdown(Shutdown::Both);
    }

    /// Replaces the device-side socket with a fresh connected Unix stream pair, shutting down the
    /// previous socket and resetting all EOF/staging flags. Call only while the machine is paused.
    pub(crate) fn replace_socket_pair(&self) -> Result<UnixStream, Error> {
        let (dev_sock, peer_sock) = UnixStream::pair().map_err(|e| Error::Io(e.kind()))?;
        dev_sock
            .set_nonblocking(true)
            .map_err(|e| Error::Io(e.kind()))?;
        let old = {
            let mut guard = lock_unpoison(&self.stream);
            std::mem::replace(&mut *guard, Arc::new(dev_sock))
        };
        let _ = old.shutdown(Shutdown::Both);
        self.peer_read_eof.store(false, Ordering::Release);
        self.peer_write_closed.store(false, Ordering::Release);
        self.tx_pending.store(false, Ordering::Release);
        self.rx_staged.store(false, Ordering::Release);
        Ok(peer_sock)
    }

    #[inline]
    pub(crate) fn peer_read_eof(&self) -> bool {
        self.peer_read_eof.load(Ordering::Acquire)
    }

    #[inline]
    fn mark_read_eof(&self) {
        self.peer_read_eof.store(true, Ordering::Release);
    }

    #[inline]
    pub(crate) fn peer_write_closed(&self) -> bool {
        self.peer_write_closed.load(Ordering::Acquire)
    }

    #[inline]
    fn mark_write_closed(&self) {
        self.peer_write_closed.store(true, Ordering::Release);
    }

    #[inline]
    pub(crate) fn tx_pending(&self) -> bool {
        self.tx_pending.load(Ordering::Acquire)
    }

    #[inline]
    fn set_tx_pending(&self, pending: bool) {
        self.tx_pending.store(pending, Ordering::Release);
    }

    #[inline]
    pub(crate) fn rx_staged(&self) -> bool {
        self.rx_staged.load(Ordering::Acquire)
    }

    #[inline]
    fn set_rx_staged(&self, staged: bool) {
        self.rx_staged.store(staged, Ordering::Release);
    }
}

struct PendingTx {
    chain: DescriptorChain,
    buf_index: usize,
    buf_offset: u32,
}

enum ReadOutcome {
    Data(usize),
    WouldBlock,
    Eof,
}

fn read_nonblocking(stream: &UnixStream, buf: &mut [u8]) -> ReadOutcome {
    loop {
        match (&*stream).read(buf) {
            Ok(0) => return ReadOutcome::Eof,
            Ok(n) => return ReadOutcome::Data(n),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return ReadOutcome::WouldBlock,
            Err(_) => return ReadOutcome::Eof,
        }
    }
}

/// Virtio console device (device type 3, single port) bridging the guest to a host Unix socket.
///
/// Once the peer has closed, guest output is accepted and discarded, and whatever the guest had
/// written that the peer did not read is lost with the socket.
pub struct AgentChannel {
    queue_max_sizes: [u16; 2],
    socket: Arc<AgentSocket>,
    pending_tx: Option<PendingTx>,
    rx_scratch: Box<[u8]>,
    rx_staged_pos: usize,
    rx_staged_end: usize,
    tx_scratch: Box<[u8]>,
}

impl AgentChannel {
    /// Creates an agent channel device backed by the host end `socket`.
    ///
    /// `input_queue_size` must be a power of two in `2..=QUEUE_MAX_SIZE`. `socket` is switched to
    /// non-blocking mode.
    pub fn new(socket: UnixStream, input_queue_size: u16) -> Result<Self, Error> {
        AgentChannelConfig { input_queue_size }.validate()?;
        let socket = Arc::new(AgentSocket::new(socket)?);
        Ok(Self {
            queue_max_sizes: [input_queue_size, QUEUE_MAX_SIZE],
            socket,
            pending_tx: None,
            rx_scratch: vec![0u8; SCRATCH_SIZE].into_boxed_slice(),
            rx_staged_pos: 0,
            rx_staged_end: 0,
            tx_scratch: vec![0u8; SCRATCH_SIZE].into_boxed_slice(),
        })
    }

    /// Creates a connected Unix stream socket pair and returns the device and embedder's socket.
    pub fn pair(input_queue_size: u16) -> Result<(Self, UnixStream), Error> {
        AgentChannelConfig { input_queue_size }.validate()?;
        let (dev_sock, peer_sock) = UnixStream::pair().map_err(|e| Error::Io(e.kind()))?;
        let dev = Self::new(dev_sock, input_queue_size)?;
        Ok((dev, peer_sock))
    }

    /// Returns the configured receive virtqueue maximum size.
    #[inline]
    pub fn input_queue_size(&self) -> u16 {
        self.queue_max_sizes[RX_QUEUE]
    }

    #[inline]
    pub(crate) fn socket(&self) -> Arc<AgentSocket> {
        Arc::clone(&self.socket)
    }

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
            if !queue.has_available(mem)? {
                break;
            }
            if self.rx_staged_pos == self.rx_staged_end {
                if self.socket.peer_read_eof() {
                    break;
                }
                let stream = self.socket.stream();
                match read_nonblocking(&stream, &mut self.rx_scratch) {
                    ReadOutcome::Data(n) => {
                        self.rx_staged_pos = 0;
                        self.rx_staged_end = n;
                        self.socket.set_rx_staged(true);
                    }
                    ReadOutcome::WouldBlock => break,
                    ReadOutcome::Eof => {
                        self.socket.mark_read_eof();
                        break;
                    }
                }
            }
            // Limit readable bytes to 0 so any readable descriptor on receiveq is rejected.
            let Some(chain) = queue.pop(mem, 0, MAX_CHAIN_BYTES)? else {
                break;
            };
            popped += 1;
            if !chain.readable.is_empty() {
                return Err(Error::Device(
                    "agent channel receive chain has readable buffers",
                ));
            }
            let mut written_total: u32 = 0;
            for buf in &chain.writable {
                let mut buf_offset: u32 = 0;
                while buf_offset < buf.len {
                    let staged_rem = self.rx_staged_end - self.rx_staged_pos;
                    if staged_rem == 0 {
                        break;
                    }
                    let buf_rem = usize::try_from(buf.len - buf_offset).unwrap_or(usize::MAX);
                    let take = staged_rem.min(buf_rem);
                    let dst_addr = buf.addr.checked_add(u64::from(buf_offset)).ok_or(
                        Error::AddressOverflow {
                            addr: buf.addr.0,
                            len: u64::from(buf_offset),
                        },
                    )?;
                    let Some(src) = self
                        .rx_scratch
                        .get(self.rx_staged_pos..self.rx_staged_pos + take)
                    else {
                        return Err(Error::Device("agent channel scratch slice out of bounds"));
                    };
                    mem.write(dst_addr, src)?;
                    self.rx_staged_pos += take;
                    if self.rx_staged_pos == self.rx_staged_end {
                        self.rx_staged_pos = 0;
                        self.rx_staged_end = 0;
                        self.socket.set_rx_staged(false);
                    }
                    let take_u32 = u32::try_from(take)
                        .map_err(|_| Error::Device("agent channel receive chunk overflow"))?;
                    buf_offset = buf_offset
                        .checked_add(take_u32)
                        .ok_or(Error::Device("agent channel receive offset overflow"))?;
                    written_total = written_total
                        .checked_add(take_u32)
                        .ok_or(Error::Device("agent channel receive length overflow"))?;
                }
                if self.rx_staged_pos == self.rx_staged_end {
                    break;
                }
            }
            queue.push_used(mem, chain.head, written_total)?;
            pushed = true;
        }
        if pushed && queue.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        let more = hit_budget
            && (!self.socket.peer_read_eof() || self.rx_staged_pos < self.rx_staged_end)
            && queue.has_available(mem)?;
        Ok(more)
    }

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
        let mut popped = 0usize;
        let mut hit_budget = false;
        loop {
            if self.pending_tx.is_none() {
                if popped >= max_pops {
                    hit_budget = true;
                    break;
                }
                // Limit writable bytes to 0 so any writable descriptor on transmitq is rejected.
                let Some(chain) = queue.pop(mem, MAX_CHAIN_BYTES, 0)? else {
                    break;
                };
                popped += 1;
                if !chain.writable.is_empty() {
                    return Err(Error::Device(
                        "agent channel transmit chain has writable buffers",
                    ));
                }
                if self.socket.peer_write_closed() {
                    // Single-port virtio console has no error status; discard so guest cannot stall.
                    queue.push_used(mem, chain.head, 0)?;
                    pushed = true;
                    continue;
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
                drain_pending_tx(pending, &self.socket, mem, &mut self.tx_scratch)?
            };

            if completed {
                if let Some(pending) = self.pending_tx.take() {
                    self.socket.set_tx_pending(false);
                    queue.push_used(mem, pending.chain.head, 0)?;
                    pushed = true;
                }
            } else {
                self.socket.set_tx_pending(true);
                break;
            }
        }
        if pushed && queue.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        let more = hit_budget && self.pending_tx.is_none() && queue.has_available(mem)?;
        Ok(more)
    }
}

fn drain_pending_tx(
    pending: &mut PendingTx,
    socket: &AgentSocket,
    mem: &GuestMemory,
    scratch: &mut [u8],
) -> Result<bool, Error> {
    if socket.peer_write_closed() {
        return Ok(true);
    }
    while let Some(buf) = pending.chain.readable.get(pending.buf_index) {
        let remaining = buf.len.saturating_sub(pending.buf_offset);
        if remaining == 0 {
            pending.buf_index += 1;
            pending.buf_offset = 0;
            continue;
        }
        let chunk_len = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(scratch.len());
        let src_addr =
            buf.addr
                .checked_add(u64::from(pending.buf_offset))
                .ok_or(Error::AddressOverflow {
                    addr: buf.addr.0,
                    len: u64::from(pending.buf_offset),
                })?;
        let Some(dst_slice) = scratch.get_mut(..chunk_len) else {
            return Err(Error::Device("agent channel scratch slice out of bounds"));
        };
        mem.read(src_addr, dst_slice)?;
        let stream = socket.stream();
        let mut slice_off = 0usize;
        while slice_off < dst_slice.len() {
            match (&*stream).write(&dst_slice[slice_off..]) {
                Ok(0) => {
                    socket.mark_write_closed();
                    return Ok(true);
                }
                Ok(n) => {
                    slice_off += n;
                    let n_u32 = u32::try_from(n)
                        .map_err(|_| Error::Device("agent channel transmit chunk overflow"))?;
                    pending.buf_offset = pending
                        .buf_offset
                        .checked_add(n_u32)
                        .ok_or(Error::Device("agent channel transmit offset overflow"))?;
                    if pending.buf_offset >= buf.len {
                        pending.buf_index += 1;
                        pending.buf_offset = 0;
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(false);
                }
                Err(_) => {
                    socket.mark_write_closed();
                    return Ok(true);
                }
            }
        }
    }
    Ok(true)
}

impl VirtioDevice for AgentChannel {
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
        if drain_pending_tx(pending, &self.socket, mem, &mut self.tx_scratch)? {
            if let Some(pending) = self.pending_tx.take() {
                self.socket.set_tx_pending(false);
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
        self.pending_tx.is_some() || self.rx_staged_pos < self.rx_staged_end
    }

    fn reset(&mut self) {
        self.pending_tx = None;
        self.rx_staged_pos = 0;
        self.rx_staged_end = 0;
        self.socket.set_tx_pending(false);
        self.socket.set_rx_staged(false);
    }
}

#[cfg(test)]
#[path = "agent_channel_test.rs"]
mod tests;
