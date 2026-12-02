//! Virtio console agent channel device (virtio 1.2, section 5.3; device ID 3).
//!
//! Single-port virtio console backed directly by a non-blocking Unix stream socket, with lossless
//! backpressure in both directions and fixed scratch buffers. Queue 0 (`receiveq`) carries
//! host-to-guest bytes and queue 1 (`transmitq`) carries guest-to-host bytes.

use core::sync::atomic::{AtomicBool, Ordering};
use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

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
    stream: UnixStream,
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
            stream,
            peer_read_eof: AtomicBool::new(false),
            peer_write_closed: AtomicBool::new(false),
            tx_pending: AtomicBool::new(false),
            rx_staged: AtomicBool::new(false),
        })
    }

    #[inline]
    pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }

    #[inline]
    pub(crate) fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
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
                match read_nonblocking(&self.socket.stream, &mut self.rx_scratch) {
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
        let mut slice_off = 0usize;
        while slice_off < dst_slice.len() {
            match (&socket.stream).write(&dst_slice[slice_off..]) {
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
mod tests {
    use super::*;
    use core::sync::atomic::AtomicUsize;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

    use crate::mem::GuestAddress;
    use crate::mmio::{
        MmioTransport, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH,
        REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH,
        REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL,
        REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
    };
    use crate::queue::VIRTQ_DESC_F_WRITE;

    const RAM_BASE: u64 = 0x1000_0000;
    const RX_DESC: u64 = RAM_BASE + 0x1000;
    const RX_AVAIL: u64 = RAM_BASE + 0x2000;
    const RX_USED: u64 = RAM_BASE + 0x3000;
    const TX_DESC: u64 = RAM_BASE + 0x4000;
    const TX_AVAIL: u64 = RAM_BASE + 0x5000;
    const TX_USED: u64 = RAM_BASE + 0x6000;
    const DATA_BASE: u64 = RAM_BASE + 0x8000;

    struct CountIrq {
        used: AtomicUsize,
        config: AtomicUsize,
    }

    impl CountIrq {
        fn new() -> Self {
            Self {
                used: AtomicUsize::new(0),
                config: AtomicUsize::new(0),
            }
        }
    }

    impl Interrupt for CountIrq {
        fn signal_used_queue(&self) {
            self.used.fetch_add(1, Ordering::AcqRel);
        }
        fn signal_config_change(&self) {
            self.config.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn make_mem(bytes: usize) -> GuestMemory {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(bytes).expect("alloc");
        let ram = GuestRam::map(&registry, region.id).expect("map");
        host.release_region(region.id).expect("release");
        GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("mem")
    }

    fn write_u32(t: &mut MmioTransport, off: u64, v: u32, mem: &GuestMemory, irq: &dyn Interrupt) {
        t.write(off, &v.to_le_bytes(), mem, irq);
    }

    fn write_desc(mem: &GuestMemory, base: u64, idx: u16, addr: u64, len: u32, flags: u16) {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        mem.write(GuestAddress(base + u64::from(idx) * 16), &raw)
            .expect("desc");
    }

    fn setup_transport(t: &mut MmioTransport, mem: &GuestMemory, irq: &dyn Interrupt, q_size: u16) {
        write_u32(t, REG_STATUS, 0, mem, irq);
        write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE, mem, irq);
        write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER, mem, irq);
        write_u32(t, REG_DRIVER_FEATURES_SEL, 1, mem, irq);
        write_u32(t, REG_DRIVER_FEATURES, 1, mem, irq);
        write_u32(
            t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            mem,
            irq,
        );
        for (q_idx, desc, avail, used) in [
            (RX_QUEUE as u32, RX_DESC, RX_AVAIL, RX_USED),
            (TX_QUEUE as u32, TX_DESC, TX_AVAIL, TX_USED),
        ] {
            mem.write(GuestAddress(avail), &[0u8; 128]).expect("avail");
            mem.write(GuestAddress(used), &[0u8; 256]).expect("used");
            write_u32(t, REG_QUEUE_SEL, q_idx, mem, irq);
            write_u32(t, REG_QUEUE_NUM, u32::from(q_size), mem, irq);
            write_u32(t, REG_QUEUE_DESC_LOW, desc as u32, mem, irq);
            write_u32(t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32, mem, irq);
            write_u32(t, REG_QUEUE_DRIVER_LOW, avail as u32, mem, irq);
            write_u32(t, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32, mem, irq);
            write_u32(t, REG_QUEUE_DEVICE_LOW, used as u32, mem, irq);
            write_u32(t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32, mem, irq);
            write_u32(t, REG_QUEUE_READY, 1, mem, irq);
        }
        write_u32(
            t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            mem,
            irq,
        );
        assert!(t.is_active());
    }

    #[test]
    fn config_rejects_invalid_input_queue_sizes() {
        for bad in [0u16, 1, 3, 5, 17, 255, 257, 512, u16::MAX] {
            assert!(AgentChannel::pair(bad).is_err());
        }
        for good in [2u16, 4, 8, 16, 32, 64, 128, 256] {
            let (dev, _peer) = AgentChannel::pair(good).expect("valid size");
            assert_eq!(dev.queue_max_sizes(), &[good, QUEUE_MAX_SIZE]);
        }
    }

    #[test]
    fn rx_only_reads_when_buffers_posted_and_stages_small_buffers() {
        let mem = make_mem(64 * 1024);
        let irq = CountIrq::new();
        let (dev, mut peer) = AgentChannel::pair(16).expect("pair");
        let mut t = MmioTransport::new(Box::new(dev)).expect("transport");
        setup_transport(&mut t, &mem, &irq, 8);

        peer.write_all(b"0123456789abcdef").expect("peer write");
        // No RX buffers posted: host_event must not read from the socket.
        t.host_event(&mem, &irq);
        assert!(!t.device().has_in_flight());

        // Post one 6-byte RX buffer: remaining 10 bytes stay staged until more buffers arrive.
        write_desc(&mem, RX_DESC, 0, DATA_BASE, 6, VIRTQ_DESC_F_WRITE);
        mem.store_u16(GuestAddress(RX_AVAIL + 4), 0, Ordering::Relaxed)
            .expect("ring 0");
        mem.store_u16(GuestAddress(RX_AVAIL + 2), 1, Ordering::Release)
            .expect("avail 1");
        t.host_event(&mem, &irq);

        assert_eq!(
            mem.load_u16(GuestAddress(RX_USED + 2), Ordering::Acquire)
                .expect("used 1"),
            1
        );
        assert!(t.device().has_in_flight());
        assert_eq!(
            t.snapshot(),
            Err(Error::SnapshotMalformed(
                "virtio device has in-flight chain"
            ))
        );
        let mut got = [0u8; 6];
        mem.read(GuestAddress(DATA_BASE), &mut got)
            .expect("read part 1");
        assert_eq!(&got, b"012345");

        // Post a 16-byte buffer to drain the staged remainder.
        write_desc(&mem, RX_DESC, 1, DATA_BASE + 16, 16, VIRTQ_DESC_F_WRITE);
        mem.store_u16(GuestAddress(RX_AVAIL + 6), 1, Ordering::Relaxed)
            .expect("ring 1");
        mem.store_u16(GuestAddress(RX_AVAIL + 2), 2, Ordering::Release)
            .expect("avail 2");
        write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);

        assert_eq!(
            mem.load_u16(GuestAddress(RX_USED + 2), Ordering::Acquire)
                .expect("used 2"),
            2
        );
        assert!(!t.device().has_in_flight());
        let mut rest = [0u8; 10];
        mem.read(GuestAddress(DATA_BASE + 16), &mut rest)
            .expect("read part 2");
        assert_eq!(&rest, b"6789abcdef");
    }

    #[test]
    fn tx_backpressure_holds_chain_until_socket_drained_and_refuses_snapshot() {
        let mem = make_mem(1024 * 1024);
        let irq = CountIrq::new();
        let (dev, mut peer) = AgentChannel::pair(16).expect("pair");
        let mut t = MmioTransport::new(Box::new(dev)).expect("transport");
        setup_transport(&mut t, &mem, &irq, 16);

        let chunk = vec![0x5au8; 64 * 1024];
        mem.write(GuestAddress(DATA_BASE), &chunk)
            .expect("write tx buf");
        write_desc(&mem, TX_DESC, 0, DATA_BASE, chunk.len() as u32, 0);

        let mut submitted: u16 = 0;
        let mut stalled = false;
        for _ in 0..64 {
            let slot = u64::from(submitted & 15);
            mem.store_u16(GuestAddress(TX_AVAIL + 4 + slot * 2), 0, Ordering::Relaxed)
                .expect("avail ring");
            submitted = submitted.wrapping_add(1);
            mem.store_u16(GuestAddress(TX_AVAIL + 2), submitted, Ordering::Release)
                .expect("avail idx");
            write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
            if t.device().has_in_flight() {
                stalled = true;
                break;
            }
        }
        assert!(stalled, "expected TX to stall once socket buffer filled");
        let used_while_stalled = mem
            .load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
            .expect("used stalled");
        assert_eq!(used_while_stalled, submitted - 1);
        assert_eq!(
            t.snapshot(),
            Err(Error::SnapshotMalformed(
                "virtio device has in-flight chain"
            ))
        );

        // Drain all submitted chunks from peer and verify the stalled chain completes cleanly.
        let expected_total = usize::from(submitted) * chunk.len();
        let mut received = 0usize;
        let mut buf = vec![0u8; 32 * 1024];
        peer.set_nonblocking(true).expect("peer nonblocking");
        while received < expected_total {
            match peer.read(&mut buf) {
                Ok(0) => panic!("unexpected EOF"),
                Ok(n) => {
                    assert!(buf[..n].iter().all(|&b| b == 0x5a));
                    received += n;
                    t.host_event(&mem, &irq);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    t.host_event(&mem, &irq);
                }
                Err(e) => panic!("peer read error: {e}"),
            }
        }
        assert!(!t.device().has_in_flight());
        assert_eq!(
            mem.load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
                .expect("used final"),
            submitted
        );
    }
}
