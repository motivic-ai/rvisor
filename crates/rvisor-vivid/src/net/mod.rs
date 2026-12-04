//! Virtio network device (virtio 1.2, section 5.1; device ID 1).
//!
//! Bridges a Linux guest's `virtio_net` driver (L2 Ethernet frames prefixed by a 12-byte
//! `virtio_net_hdr_v1`) to rvisor's L3 `Switch` / `NicPort` via [`NetBackend`] and
//! [`ShmNicBackend`].
//!
//! # Security invariants
//!
//! Everything read from guest RAM is hostile input. Descriptor chains are validated once by
//! [`Queue::pop`], copied into host-local scratch buffers, and parsed strictly from those copies.
//! Every notification pass is bounded by [`MAX_TX_PER_NOTIFY`] / [`MAX_RX_PER_NOTIFY`], and the
//! local ARP/NDP control-reply queue is bounded by [`MAX_CONTROL_REPLIES`].

mod l2_shim;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::io;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use rvisor_worker_switch::{
    NicFrame, NicFrameFlags, SharedMemNicPort, ShmNicError, VirtNicFrameHeader, WardenShmNicHandle,
};

use crate::device::{Interrupt, VirtioDevice, read_config_slice};
use crate::error::Error;
use crate::mem::GuestMemory;
use crate::queue::Queue;

use self::l2_shim::{TxAction, classify_tx_frame, wrap_rx_eth_frame, wrap_rx_l3_packet};

/// Virtio device type ID for a network device (`VIRTIO_ID_NET`).
pub const VIRTIO_ID_NET: u32 = 1;

/// Receive virtqueue index (`receiveq1`, host to guest).
pub const NET_RX_QUEUE: usize = 0;

/// Transmit virtqueue index (`transmitq1`, guest to host).
pub const NET_TX_QUEUE: usize = 1;

/// Maximum supported virtqueue size for virtio-net.
pub const NET_QUEUE_MAX_SIZE: u16 = 256;

/// Default virtqueue size for virtio-net.
pub const DEFAULT_NET_QUEUE_SIZE: u16 = 256;

/// Default MTU advertised in configuration space.
pub const DEFAULT_NET_MTU: u16 = 1500;

/// Minimum valid IPv4 MTU (RFC 791).
pub const MIN_NET_MTU: u16 = 68;

/// Feature bit 3: device reports maximum MTU in configuration space (`VIRTIO_NET_F_MTU`).
pub const VIRTIO_NET_F_MTU: u64 = 1 << 3;

/// Feature bit 5: device has given MAC address (`VIRTIO_NET_F_MAC`).
pub const VIRTIO_NET_F_MAC: u64 = 1 << 5;

/// Feature bit 16: configuration status field is available (`VIRTIO_NET_F_STATUS`).
pub const VIRTIO_NET_F_STATUS: u64 = 1 << 16;

/// Link status bit: link is up (`VIRTIO_NET_S_LINK_UP`).
pub const VIRTIO_NET_S_LINK_UP: u16 = 1;

/// Byte length of `struct virtio_net_hdr_v1` (virtio 1.2, section 5.1.6).
pub const VIRTIO_NET_HDR_LEN: usize = 12;

/// Byte length of an untagged Ethernet II header.
pub const ETH_HDR_LEN: usize = 14;

/// Synthetic gateway MAC address used for ARP/NDP replies and RX Ethernet source addresses.
pub const GATEWAY_MAC: [u8; 6] = [0x02, 0x72, 0x76, 0x00, 0x00, 0x01];

/// Default locally administered unicast MAC address for a Vivid guest NIC.
pub const DEFAULT_GUEST_MAC: [u8; 6] = [0x02, 0x72, 0x76, 0x00, 0x00, 0x02];

const MAX_TX_PER_NOTIFY: usize = 64;
const MAX_RX_PER_NOTIFY: usize = 64;
const MAX_CONTROL_REPLIES: usize = 16;

// Maximum single-frame TX chain: 12-byte virtio header + 14-byte Ethernet + 65,535-byte IP.
const MAX_TX_CHAIN_BYTES: u64 = (VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + 65_535) as u64;
// Generous upper bound for guest-supplied writable RX buffers.
const MAX_RX_CHAIN_BYTES: u64 = 256 * 1024;
// Configuration space size: mac[6] + status[2] + max_virtqueue_pairs[2] + mtu[2].
const NET_CONFIG_LEN: usize = 12;

/// Configuration for a virtio-net device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetConfig {
    /// Guest MAC address (must be non-zero and unicast: `(mac[0] & 1) == 0`).
    pub mac: [u8; 6],
    /// Maximum transmission unit in bytes (`68..=65535`, default `1500`).
    pub mtu: u16,
    /// Maximum queue size for both RX and TX virtqueues (power of two in `2..=256`).
    pub queue_size: u16,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            mac: DEFAULT_GUEST_MAC,
            mtu: DEFAULT_NET_MTU,
            queue_size: DEFAULT_NET_QUEUE_SIZE,
        }
    }
}

impl NetConfig {
    /// Validates MAC address, MTU, and virtqueue size.
    pub(crate) fn validate(self) -> Result<(), Error> {
        if self.mac == [0u8; 6] || (self.mac[0] & 1) != 0 {
            return Err(Error::Device(
                "virtio-net MAC address must be non-zero unicast",
            ));
        }
        if self.mtu < MIN_NET_MTU {
            return Err(Error::Device("virtio-net MTU must be at least 68 bytes"));
        }
        if self.queue_size < 2
            || !self.queue_size.is_power_of_two()
            || self.queue_size > NET_QUEUE_MAX_SIZE
        {
            return Err(Error::InvalidQueueSize(u32::from(self.queue_size)));
        }
        Ok(())
    }
}

/// L3 IP packet backend for a virtio [`Net`] device.
pub trait NetBackend: Send {
    /// Sends one raw L3 IPv4 or IPv6 packet toward the host switch.
    ///
    /// Returns `Ok(true)` if accepted, or `Ok(false)` if dropped (e.g., ring full or closed).
    fn send_l3(&mut self, ip_packet: &[u8]) -> io::Result<bool>;

    /// Receives one raw L3 IPv4 or IPv6 packet from the host switch into `out`.
    ///
    /// Returns `Ok(true)` if a packet was written into `out`, or `Ok(false)` if none is ready.
    fn recv_l3(&mut self, out: &mut Vec<u8>) -> io::Result<bool>;

    /// Duplicates a pollable file descriptor signaled when RX frames arrive from the host.
    fn clone_rx_wake_fd(&self) -> io::Result<Option<OwnedFd>> {
        Ok(None)
    }

    /// Arms host RX wakeup notifications before the device thread blocks in `poll`.
    ///
    /// Returns `Ok(true)` if frames are already pending so the caller should drain immediately
    /// instead of sleeping, and `Ok(false)` if wakeup is armed (or the backend is closed).
    fn arm_rx_wakeup(&self) -> io::Result<bool> {
        Ok(false)
    }

    /// Disarms host RX wakeup notifications and drains any pending wakeup event.
    fn disarm_rx_wakeup(&self) -> io::Result<()> {
        Ok(())
    }

    /// Closes the backend, waking any peer waiting on it.
    fn close(&self) {}
}

impl<B: NetBackend + ?Sized> NetBackend for Box<B> {
    fn send_l3(&mut self, ip_packet: &[u8]) -> io::Result<bool> {
        (**self).send_l3(ip_packet)
    }

    fn recv_l3(&mut self, out: &mut Vec<u8>) -> io::Result<bool> {
        (**self).recv_l3(out)
    }

    fn clone_rx_wake_fd(&self) -> io::Result<Option<OwnedFd>> {
        (**self).clone_rx_wake_fd()
    }

    fn arm_rx_wakeup(&self) -> io::Result<bool> {
        (**self).arm_rx_wakeup()
    }

    fn disarm_rx_wakeup(&self) -> io::Result<()> {
        (**self).disarm_rx_wakeup()
    }

    fn close(&self) {
        (**self).close();
    }
}

/// Production [`NetBackend`] backed by a `rvisor-worker-switch` shared-memory NIC ring
/// ([`WardenShmNicHandle`]), paired with a switch-side [`SharedMemNicPort`] (`NicPort`).
pub struct ShmNicBackend {
    handle: WardenShmNicHandle,
    tx_frame: NicFrame,
}

impl ShmNicBackend {
    /// Wraps an attached [`WardenShmNicHandle`].
    pub fn new(handle: WardenShmNicHandle) -> Self {
        Self {
            handle,
            tx_frame: NicFrame::new_ip(Vec::with_capacity(2048)),
        }
    }

    /// Creates a locally paired `(Arc<SharedMemNicPort>, ShmNicBackend)` ready to register on a
    /// `rvisor_worker_switch::Switch` and attach to a Vivid `Machine`.
    pub fn pair() -> Result<(Arc<SharedMemNicPort>, Self), ShmNicError> {
        let (port, handle) = SharedMemNicPort::pair()?;
        Ok((Arc::new(port), Self::new(handle)))
    }

    /// Returns a shared reference to the underlying [`WardenShmNicHandle`].
    #[inline]
    pub fn handle(&self) -> &WardenShmNicHandle {
        &self.handle
    }

    /// Consumes this backend and returns the underlying [`WardenShmNicHandle`].
    #[inline]
    pub fn into_inner(self) -> WardenShmNicHandle {
        self.handle
    }
}

impl NetBackend for ShmNicBackend {
    fn send_l3(&mut self, ip_packet: &[u8]) -> io::Result<bool> {
        let payload_len = u32::try_from(ip_packet.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "IP packet length overflow")
        })?;
        self.tx_frame.header = VirtNicFrameHeader::new(NicFrameFlags::NORMAL, payload_len, 0);
        self.tx_frame.payload.clear();
        self.tx_frame.payload.extend_from_slice(ip_packet);
        match self.handle.tx_send(&self.tx_frame) {
            Ok(_) => Ok(true),
            Err(err) if err.is_would_block() || err.is_closed() => Ok(false),
            Err(err) => Err(io::Error::other(err)),
        }
    }

    fn recv_l3(&mut self, out: &mut Vec<u8>) -> io::Result<bool> {
        match self.handle.try_recv_into(out) {
            Ok(_) => Ok(true),
            Err(err) if err.is_would_block() || err.is_closed() => Ok(false),
            Err(err) => Err(io::Error::other(err)),
        }
    }

    fn clone_rx_wake_fd(&self) -> io::Result<Option<OwnedFd>> {
        self.handle.rx_wake_fd().try_clone_to_owned().map(Some)
    }

    fn arm_rx_wakeup(&self) -> io::Result<bool> {
        if self.handle.is_closed() {
            return Ok(false);
        }
        // `RingConsumer::arm_wakeup` returns `Ok(true)` when armed (ring empty) and `Ok(false)`
        // when frames are already pending or the ring closed.
        match self.handle.arm_rx_wakeup() {
            Ok(true) => Ok(false),
            Ok(false) => Ok(!self.handle.is_closed()),
            Err(err) if err.is_closed() => Ok(false),
            Err(err) => Err(io::Error::other(err)),
        }
    }

    fn disarm_rx_wakeup(&self) -> io::Result<()> {
        match self.handle.disarm_rx_wakeup() {
            Ok(()) => Ok(()),
            Err(err) if err.is_closed() => Ok(()),
            Err(err) => Err(io::Error::other(err)),
        }
    }

    fn close(&self) {
        self.handle.close();
    }
}

/// Virtio network device (device type 1, single RX/TX queue pair) with L2 Ethernet <-> L3 IP shim.
pub struct Net<B: NetBackend> {
    backend: B,
    config: NetConfig,
    queue_max_sizes: [u16; 2],
    config_space: [u8; NET_CONFIG_LEN],
    tx_scratch: Vec<u8>,
    rx_l3_scratch: Vec<u8>,
    /// Prepared RX frame (`virtio_net_hdr_v1` + Ethernet II frame) waiting to be copied into the
    /// next popped RX descriptor chain. Non-empty iff a prepared frame is stashed (preserved if
    /// `Queue::pop` returns `Ok(None)`).
    rx_frame_scratch: Vec<u8>,
    control_replies: VecDeque<Vec<u8>>,
}

impl<B: NetBackend> Net<B> {
    /// Creates a new virtio-net device backed by `backend` with the given `config`.
    pub fn new(backend: B, config: NetConfig) -> Result<Self, Error> {
        config.validate()?;
        let mut config_space = [0u8; NET_CONFIG_LEN];
        config_space[0..6].copy_from_slice(&config.mac);
        config_space[6..8].copy_from_slice(&VIRTIO_NET_S_LINK_UP.to_le_bytes());
        config_space[8..10].copy_from_slice(&1u16.to_le_bytes());
        config_space[10..12].copy_from_slice(&config.mtu.to_le_bytes());

        Ok(Self {
            backend,
            config,
            queue_max_sizes: [config.queue_size, config.queue_size],
            config_space,
            tx_scratch: Vec::with_capacity(2048),
            rx_l3_scratch: Vec::with_capacity(2048),
            rx_frame_scratch: Vec::with_capacity(2048),
            control_replies: VecDeque::with_capacity(MAX_CONTROL_REPLIES),
        })
    }

    /// Returns the validated [`NetConfig`] of this device.
    #[inline]
    pub fn config(&self) -> NetConfig {
        self.config
    }

    /// Duplicates the backend's pollable RX wakeup file descriptor, if any.
    pub fn clone_rx_wake_fd(&self) -> io::Result<Option<OwnedFd>> {
        self.backend.clone_rx_wake_fd()
    }

    /// Returns a shared reference to the underlying backend.
    #[inline]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns a mutable reference to the underlying backend.
    #[inline]
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    #[inline]
    fn has_pending_rx(&self) -> bool {
        !self.rx_frame_scratch.is_empty() || !self.control_replies.is_empty()
    }

    fn process_tx(
        &mut self,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        let Some(q) = queues.get_mut(NET_TX_QUEUE) else {
            return Ok(false);
        };
        if !q.is_ready() {
            return Ok(false);
        }

        let max_pops = usize::from(q.size()).min(MAX_TX_PER_NOTIFY);
        let mut popped = 0usize;
        let mut pushed = false;
        let mut hit_budget = false;

        loop {
            if popped >= max_pops {
                hit_budget = true;
                break;
            }
            // Limit writable bytes to 0 so any writable descriptor on transmitq is rejected.
            let Some(chain) = q.pop(mem, MAX_TX_CHAIN_BYTES, 0)? else {
                break;
            };
            popped += 1;
            if !chain.writable.is_empty() {
                return Err(Error::Device(
                    "virtio-net transmit chain has writable buffers",
                ));
            }

            self.tx_scratch.clear();
            for buf in &chain.readable {
                let len = usize::try_from(buf.len)
                    .map_err(|_| Error::Device("virtio-net transmit buffer length overflow"))?;
                let start = self.tx_scratch.len();
                let new_len = start
                    .checked_add(len)
                    .ok_or(Error::Device("virtio-net transmit frame length overflow"))?;
                self.tx_scratch.resize(new_len, 0);
                let Some(dst) = self.tx_scratch.get_mut(start..new_len) else {
                    return Err(Error::Device("virtio-net transmit scratch out of bounds"));
                };
                mem.read(buf.addr, dst)?;
            }

            self.handle_tx_frame()?;
            q.push_used(mem, chain.head, 0)?;
            pushed = true;
        }

        if pushed && q.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        let more = hit_budget && q.has_available(mem)?;
        Ok(more)
    }

    fn handle_tx_frame(&mut self) -> Result<(), Error> {
        match classify_tx_frame(&self.tx_scratch) {
            TxAction::ControlReply(reply) => {
                if self.control_replies.len() < MAX_CONTROL_REPLIES {
                    self.control_replies.push_back(reply);
                }
                Ok(())
            }
            TxAction::SendL3(payload) => match self.backend.send_l3(payload) {
                Ok(_) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(()),
                Err(err) => Err(Error::Io(err.kind())),
            },
            TxAction::Drop => Ok(()),
        }
    }

    fn process_rx(
        &mut self,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        let Some(q) = queues.get_mut(NET_RX_QUEUE) else {
            return Ok(false);
        };
        if !q.is_ready() {
            return Ok(false);
        }

        let max_pops = usize::from(q.size()).min(MAX_RX_PER_NOTIFY);
        let mut popped = 0usize;
        let mut pushed = false;
        let mut hit_budget = false;

        loop {
            if popped >= max_pops {
                hit_budget = true;
                break;
            }
            // Check availability before popping from the backend or control queue so frames are
            // not pulled unnecessarily when the guest has no posted RX buffers.
            if !q.has_available(mem)? {
                break;
            }

            if self.rx_frame_scratch.is_empty() && !self.prepare_next_rx_frame()? {
                break;
            }

            // Limit readable bytes to 0 so any readable descriptor on receiveq is rejected.
            // If `q.pop` returns `Ok(None)` (e.g. a guest rolled back `avail.idx`), the prepared
            // frame remains stashed in `self.rx_frame_scratch` for the next pass.
            let Some(chain) = q.pop(mem, 0, MAX_RX_CHAIN_BYTES)? else {
                break;
            };
            popped += 1;
            if !chain.readable.is_empty() {
                return Err(Error::Device(
                    "virtio-net receive chain has readable buffers",
                ));
            }

            let mut total_writable: u64 = 0;
            for buf in &chain.writable {
                total_writable = total_writable.saturating_add(u64::from(buf.len));
            }
            let frame_len = self.rx_frame_scratch.len();
            if total_writable < frame_len as u64 {
                // Drop oversized frame cleanly without leaking the descriptor or faulting.
                self.rx_frame_scratch.clear();
                q.push_used(mem, chain.head, 0)?;
                pushed = true;
                continue;
            }

            let mut offset = 0usize;
            for buf in &chain.writable {
                let remaining = frame_len - offset;
                if remaining == 0 {
                    break;
                }
                let take = usize::try_from(buf.len)
                    .unwrap_or(usize::MAX)
                    .min(remaining);
                let Some(src) = self.rx_frame_scratch.get(offset..offset + take) else {
                    return Err(Error::Device("virtio-net receive scratch out of bounds"));
                };
                mem.write(buf.addr, src)?;
                offset += take;
            }

            self.rx_frame_scratch.clear();
            let written_u32 = u32::try_from(frame_len)
                .map_err(|_| Error::Device("virtio-net receive frame length overflow"))?;
            q.push_used(mem, chain.head, written_u32)?;
            pushed = true;
        }

        if pushed && q.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        let more = hit_budget && q.has_available(mem)?;
        Ok(more)
    }

    fn prepare_next_rx_frame(&mut self) -> Result<bool, Error> {
        if let Some(eth_frame) = self.control_replies.pop_front() {
            wrap_rx_eth_frame(&eth_frame, &mut self.rx_frame_scratch);
            return Ok(true);
        }

        for _ in 0..MAX_RX_PER_NOTIFY {
            self.rx_l3_scratch.clear();
            match self.backend.recv_l3(&mut self.rx_l3_scratch) {
                Ok(true) => {
                    if wrap_rx_l3_packet(
                        &self.config.mac,
                        &self.rx_l3_scratch,
                        &mut self.rx_frame_scratch,
                    ) {
                        return Ok(true);
                    }
                }
                Ok(false) => return Ok(false),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(err) => return Err(Error::Io(err.kind())),
            }
        }
        Ok(false)
    }
}

impl<B: NetBackend> VirtioDevice for Net<B> {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_NET
    }

    fn features(&self) -> u64 {
        VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | VIRTIO_NET_F_MTU
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_max_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_slice(&self.config_space, offset, data);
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
        match queue {
            NET_TX_QUEUE => {
                let mut more = self.process_tx(queues, mem, irq)?;
                if self.has_pending_rx() && self.process_rx(queues, mem, irq)? {
                    more = true;
                }
                Ok(more)
            }
            NET_RX_QUEUE => self.process_rx(queues, mem, irq),
            _ => Ok(false),
        }
    }

    fn host_event(
        &mut self,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        if let Err(err) = self.backend.disarm_rx_wakeup()
            && err.kind() != io::ErrorKind::WouldBlock
        {
            return Err(Error::Io(err.kind()));
        }
        let tx_more = self.process_tx(queues, mem, irq)?;
        let rx_more = self.process_rx(queues, mem, irq)?;
        Ok(tx_more || rx_more)
    }

    fn arm_host_wakeup(&mut self, queues: &[Queue], mem: &GuestMemory) -> Result<bool, Error> {
        let Some(rx_q) = queues.get(NET_RX_QUEUE) else {
            return Ok(false);
        };
        if !rx_q.is_ready() || !rx_q.has_available(mem)? {
            return Ok(false);
        }
        if self.has_pending_rx() {
            return Ok(true);
        }
        self.backend
            .arm_rx_wakeup()
            .map_err(|e| Error::Io(e.kind()))
    }

    fn has_in_flight(&self) -> bool {
        false
    }

    fn reset(&mut self) {
        self.control_replies.clear();
        self.rx_frame_scratch.clear();
    }
}
