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

use std::collections::VecDeque;
use std::io;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use rvisor_worker_switch::{
    NicFrame, NicFrameFlags, SharedMemNicPort, ShmNicError, VirtNicFrameHeader, WardenShmNicHandle,
};

use crate::device::{Interrupt, VirtioDevice};
use crate::error::Error;
use crate::mem::GuestMemory;
use crate::queue::Queue;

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

const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;
const ETHERTYPE_IPV6: u16 = 0x86dd;

const ARP_HTYPE_ETHERNET: u16 = 1;
const ARP_OPER_REQUEST: u16 = 1;
const ARP_OPER_REPLY: u16 = 2;
const ARP_PACKET_LEN: usize = 28;
const ARP_FRAME_LEN: usize = ETH_HDR_LEN + ARP_PACKET_LEN;

const IPV4_MIN_HDR_LEN: usize = 20;
const IPV6_HDR_LEN: usize = 40;
const IPPROTO_ICMPV6: u8 = 58;
const ICMPV6_TYPE_NS: u8 = 135;
const ICMPV6_TYPE_NA: u8 = 136;
const ICMPV6_NS_MIN_LEN: usize = 24;
const ICMPV6_NA_LEN: usize = 32; // 24-byte NA + 8-byte Target Link-Layer Address option
const ICMPV6_NA_FLAGS_RSO: u32 = 0xe000_0000;
const ICMPV6_OPT_TARGET_LLA: u8 = 2;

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
    negotiated_features: u64,
    tx_scratch: Vec<u8>,
    rx_l3_scratch: Vec<u8>,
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
            negotiated_features: 0,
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

            self.handle_tx_frame();
            q.push_used(mem, chain.head, 0)?;
            pushed = true;
        }

        if pushed && q.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        let more = hit_budget && q.has_available(mem)?;
        Ok(more)
    }

    fn handle_tx_frame(&mut self) {
        let raw = &self.tx_scratch;
        if raw.len() < VIRTIO_NET_HDR_LEN + ETH_HDR_LEN {
            return;
        }
        // Slice 1 negotiates neither CSUM nor GSO; drop frames requesting offloads.
        let hdr_flags = raw[0];
        let gso_type = raw[1];
        if hdr_flags != 0 || gso_type != 0 {
            return;
        }

        let eth = &raw[VIRTIO_NET_HDR_LEN..];
        let src_mac: [u8; 6] = [eth[6], eth[7], eth[8], eth[9], eth[10], eth[11]];
        let ethertype = u16::from_be_bytes([eth[12], eth[13]]);
        let payload = &eth[ETH_HDR_LEN..];

        match ethertype {
            ETHERTYPE_ARP => {
                if let Some(reply) = synthesize_arp_reply(src_mac, payload)
                    && self.control_replies.len() < MAX_CONTROL_REPLIES
                {
                    self.control_replies.push_back(reply);
                }
            }
            ETHERTYPE_IPV4 => {
                if payload.len() >= IPV4_MIN_HDR_LEN && (payload[0] >> 4) == 4 {
                    let _ = self.backend.send_l3(payload);
                }
            }
            ETHERTYPE_IPV6 => {
                if payload.len() < IPV6_HDR_LEN || (payload[0] >> 4) != 6 {
                    return;
                }
                if payload[6] == IPPROTO_ICMPV6
                    && payload.len() >= IPV6_HDR_LEN + ICMPV6_NS_MIN_LEN
                    && payload[IPV6_HDR_LEN] == ICMPV6_TYPE_NS
                    && payload[IPV6_HDR_LEN + 1] == 0
                {
                    if let Some(reply) = synthesize_ndp_na(src_mac, payload)
                        && self.control_replies.len() < MAX_CONTROL_REPLIES
                    {
                        self.control_replies.push_back(reply);
                    }
                    return;
                }
                // Drop L2/IPv6 multicast (e.g. Router Solicitation, MLD) locally.
                if payload[24] == 0xff {
                    return;
                }
                let _ = self.backend.send_l3(payload);
            }
            _ => {}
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
            // never dropped when the guest has no posted RX buffers.
            if !q.has_available(mem)? {
                break;
            }

            if !self.prepare_next_rx_frame() {
                break;
            }

            // Limit readable bytes to 0 so any readable descriptor on receiveq is rejected.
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

    fn prepare_next_rx_frame(&mut self) -> bool {
        if let Some(eth_frame) = self.control_replies.pop_front() {
            self.rx_frame_scratch.clear();
            self.rx_frame_scratch
                .reserve(VIRTIO_NET_HDR_LEN + eth_frame.len());
            self.rx_frame_scratch
                .extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
            self.rx_frame_scratch.extend_from_slice(&eth_frame);
            return true;
        }

        for _ in 0..MAX_RX_PER_NOTIFY {
            self.rx_l3_scratch.clear();
            match self.backend.recv_l3(&mut self.rx_l3_scratch) {
                Ok(true) => {
                    let ethertype = match self.rx_l3_scratch.first().map(|b| b >> 4) {
                        Some(4) if self.rx_l3_scratch.len() >= IPV4_MIN_HDR_LEN => ETHERTYPE_IPV4,
                        Some(6) if self.rx_l3_scratch.len() >= IPV6_HDR_LEN => ETHERTYPE_IPV6,
                        _ => continue,
                    };
                    self.rx_frame_scratch.clear();
                    self.rx_frame_scratch
                        .reserve(VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + self.rx_l3_scratch.len());
                    self.rx_frame_scratch
                        .extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
                    self.rx_frame_scratch.extend_from_slice(&self.config.mac);
                    self.rx_frame_scratch.extend_from_slice(&GATEWAY_MAC);
                    self.rx_frame_scratch
                        .extend_from_slice(&ethertype.to_be_bytes());
                    self.rx_frame_scratch.extend_from_slice(&self.rx_l3_scratch);
                    return true;
                }
                Ok(false) | Err(_) => return false,
            }
        }
        false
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
        for (i, dst) in data.iter_mut().enumerate() {
            let pos = offset
                .checked_add(i as u64)
                .and_then(|v| usize::try_from(v).ok());
            *dst = pos
                .and_then(|p| self.config_space.get(p).copied())
                .unwrap_or(0);
        }
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn activate(&mut self, features: u64) -> Result<(), Error> {
        self.negotiated_features = features;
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
                if !self.control_replies.is_empty() && self.process_rx(queues, mem, irq)? {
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
        let _ = self.backend.disarm_rx_wakeup();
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
        if !self.control_replies.is_empty() {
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
        self.negotiated_features = 0;
    }
}

/// Synthesizes a 42-byte Ethernet ARP Reply for a valid IPv4-over-Ethernet ARP Request.
fn synthesize_arp_reply(src_mac: [u8; 6], arp: &[u8]) -> Option<Vec<u8>> {
    if arp.len() < ARP_PACKET_LEN {
        return None;
    }
    let htype = u16::from_be_bytes([arp[0], arp[1]]);
    let ptype = u16::from_be_bytes([arp[2], arp[3]]);
    let hlen = arp[4];
    let plen = arp[5];
    let oper = u16::from_be_bytes([arp[6], arp[7]]);
    if htype != ARP_HTYPE_ETHERNET
        || ptype != ETHERTYPE_IPV4
        || hlen != 6
        || plen != 4
        || oper != ARP_OPER_REQUEST
    {
        return None;
    }
    let sha = &arp[8..14];
    let spa = &arp[14..18];
    let tpa = &arp[24..28];
    // Ignore probe/gratuitous ARP where target IP is unspecified or equals sender IP.
    if tpa == [0u8; 4] || tpa == spa {
        return None;
    }

    let mut frame = vec![0u8; ARP_FRAME_LEN];
    // Ethernet header
    frame[0..6].copy_from_slice(&src_mac);
    frame[6..12].copy_from_slice(&GATEWAY_MAC);
    frame[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
    // ARP payload
    frame[14..16].copy_from_slice(&ARP_HTYPE_ETHERNET.to_be_bytes());
    frame[16..18].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
    frame[18] = 6;
    frame[19] = 4;
    frame[20..22].copy_from_slice(&ARP_OPER_REPLY.to_be_bytes());
    frame[22..28].copy_from_slice(&GATEWAY_MAC);
    frame[28..32].copy_from_slice(tpa);
    frame[32..38].copy_from_slice(sha);
    frame[38..42].copy_from_slice(spa);
    Some(frame)
}

/// Synthesizes an Ethernet + IPv6 + ICMPv6 Neighbor Advertisement for a non-DAD Neighbor
/// Solicitation.
///
/// DAD (Duplicate Address Detection, `src_ip == ::`) is silently ignored so Linux does not mark
/// its own IPv6 address `dadfailed`.
fn synthesize_ndp_na(src_mac: [u8; 6], ipv6: &[u8]) -> Option<Vec<u8>> {
    if ipv6.len() < IPV6_HDR_LEN + ICMPV6_NS_MIN_LEN {
        return None;
    }
    let src_ip = &ipv6[8..24];
    if src_ip == [0u8; 16] {
        // DAD Neighbor Solicitation: MUST NOT reply.
        return None;
    }
    let target_ip = &ipv6[IPV6_HDR_LEN + 8..IPV6_HDR_LEN + 24];
    if target_ip[0] == 0xff {
        // RFC 4861 §7.1.1: Target Address must not be a multicast address.
        return None;
    }

    let total_len = ETH_HDR_LEN + IPV6_HDR_LEN + ICMPV6_NA_LEN;
    let mut frame = vec![0u8; total_len];

    // Ethernet header (0..14)
    frame[0..6].copy_from_slice(&src_mac);
    frame[6..12].copy_from_slice(&GATEWAY_MAC);
    frame[12..14].copy_from_slice(&ETHERTYPE_IPV6.to_be_bytes());

    // IPv6 header (14..54)
    let v6 = &mut frame[ETH_HDR_LEN..ETH_HDR_LEN + IPV6_HDR_LEN];
    v6[0] = 0x60;
    v6[4..6].copy_from_slice(&(ICMPV6_NA_LEN as u16).to_be_bytes());
    v6[6] = IPPROTO_ICMPV6;
    v6[7] = 255; // RFC 4861 requires hop limit = 255
    v6[8..24].copy_from_slice(target_ip);
    v6[24..40].copy_from_slice(src_ip);

    // ICMPv6 Neighbor Advertisement (54..86)
    let icmp_start = ETH_HDR_LEN + IPV6_HDR_LEN;
    let icmp = &mut frame[icmp_start..icmp_start + ICMPV6_NA_LEN];
    icmp[0] = ICMPV6_TYPE_NA;
    icmp[1] = 0;
    // icmp[2..4] = checksum (filled below)
    icmp[4..8].copy_from_slice(&ICMPV6_NA_FLAGS_RSO.to_be_bytes());
    icmp[8..24].copy_from_slice(target_ip);
    // Option: Target Link-Layer Address (type=2, length=1 unit of 8 bytes, MAC=GATEWAY_MAC)
    icmp[24] = ICMPV6_OPT_TARGET_LLA;
    icmp[25] = 1;
    icmp[26..32].copy_from_slice(&GATEWAY_MAC);

    let csum = icmpv6_checksum(target_ip, src_ip, icmp);
    icmp[2..4].copy_from_slice(&csum.to_be_bytes());

    Some(frame)
}

/// Computes the RFC 4443 ICMPv6 checksum over the IPv6 pseudo-header and ICMPv6 payload.
fn icmpv6_checksum(src_ip: &[u8], dst_ip: &[u8], icmpv6: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let add_slice = |acc: &mut u32, bytes: &[u8]| {
        let (chunks, remainder) = bytes.as_chunks::<2>();
        for &chunk in chunks {
            *acc += u32::from(u16::from_be_bytes(chunk));
        }
        if let Some(&last) = remainder.first() {
            *acc += u32::from(u16::from_be_bytes([last, 0]));
        }
    };

    add_slice(&mut sum, src_ip);
    add_slice(&mut sum, dst_ip);
    add_slice(&mut sum, &(icmpv6.len() as u32).to_be_bytes());
    add_slice(&mut sum, &[0, 0, 0, IPPROTO_ICMPV6]);
    add_slice(&mut sum, icmpv6);

    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};
    use rvisor_protocol::{JobId, PlacementEpoch};
    use rvisor_worker_switch::{
        AddressConfig, DNS_TYPE_AAAA, EgressPolicy, InMemoryAliasDirectory,
        InMemoryLocationDirectory, ManualClock, MockUpstreamResolver, RateLimits,
        SandboxRegistration, Switch, SwitchConfig, TunnelTransport, UdpTunnelTransport,
        build_dns_query, build_ipv6_udp_packet, parse_ip_packet,
    };

    use crate::mem::GuestAddress;
    use crate::mmio::{
        MmioTransport, REG_CONFIG, REG_DEVICE_FEATURES, REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID,
        REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
        REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
        REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS,
        STATUS_ACKNOWLEDGE, STATUS_DEVICE_NEEDS_RESET, STATUS_DRIVER, STATUS_DRIVER_OK,
        STATUS_FEATURES_OK, VIRTIO_F_VERSION_1,
    };
    use crate::queue::VIRTQ_DESC_F_WRITE;

    const RAM_BASE: u64 = 0x1000_0000;
    const RAM_SIZE: usize = 512 * 1024;
    const Q_SIZE: u16 = 16;

    const RX_DESC: u64 = RAM_BASE + 0x1000;
    const RX_AVAIL: u64 = RAM_BASE + 0x2000;
    const RX_USED: u64 = RAM_BASE + 0x3000;
    const TX_DESC: u64 = RAM_BASE + 0x4000;
    const TX_AVAIL: u64 = RAM_BASE + 0x5000;
    const TX_USED: u64 = RAM_BASE + 0x6000;
    const BUF_BASE: u64 = RAM_BASE + 0x10000;

    struct TestIrq {
        used: AtomicUsize,
        config: AtomicUsize,
    }

    impl TestIrq {
        fn new() -> Self {
            Self {
                used: AtomicUsize::new(0),
                config: AtomicUsize::new(0),
            }
        }
    }

    impl Interrupt for TestIrq {
        fn signal_used_queue(&self) {
            self.used.fetch_add(1, Ordering::AcqRel);
        }

        fn signal_config_change(&self) {
            self.config.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn test_mem() -> GuestMemory {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(RAM_SIZE).expect("alloc guest RAM");
        let ram = GuestRam::map(&registry, region.id).expect("map guest RAM");
        let _ = host.release_region(region.id);
        GuestMemory::new(vec![(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("GuestMemory")
    }

    fn write_u32(t: &mut MmioTransport, mem: &GuestMemory, irq: &TestIrq, off: u64, val: u32) {
        t.write(off, &val.to_le_bytes(), mem, irq);
    }

    fn read_u32(t: &mut MmioTransport, off: u64) -> u32 {
        let mut buf = [0u8; 4];
        t.read(off, &mut buf);
        u32::from_le_bytes(buf)
    }

    fn setup_transport(
        dev: Net<Box<dyn NetBackend>>,
        mem: &GuestMemory,
    ) -> (MmioTransport, TestIrq) {
        let mut t = MmioTransport::new(Box::new(dev)).expect("MmioTransport::new");
        let irq = TestIrq::new();

        assert_eq!(read_u32(&mut t, REG_DEVICE_ID), VIRTIO_ID_NET);
        write_u32(&mut t, mem, &irq, REG_STATUS, STATUS_ACKNOWLEDGE);
        write_u32(
            &mut t,
            mem,
            &irq,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        );

        write_u32(&mut t, mem, &irq, REG_DEVICE_FEATURES_SEL, 0);
        let feat_lo = read_u32(&mut t, REG_DEVICE_FEATURES);
        write_u32(&mut t, mem, &irq, REG_DEVICE_FEATURES_SEL, 1);
        let feat_hi = read_u32(&mut t, REG_DEVICE_FEATURES);
        let offered = u64::from(feat_lo) | (u64::from(feat_hi) << 32);
        assert_eq!(
            offered,
            VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | VIRTIO_NET_F_MTU
        );

        write_u32(&mut t, mem, &irq, REG_DRIVER_FEATURES_SEL, 0);
        write_u32(&mut t, mem, &irq, REG_DRIVER_FEATURES, feat_lo);
        write_u32(&mut t, mem, &irq, REG_DRIVER_FEATURES_SEL, 1);
        write_u32(&mut t, mem, &irq, REG_DRIVER_FEATURES, feat_hi);

        write_u32(
            &mut t,
            mem,
            &irq,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        assert_ne!(read_u32(&mut t, REG_STATUS) & STATUS_FEATURES_OK, 0);

        for (q_idx, desc, avail, used) in [
            (NET_RX_QUEUE as u32, RX_DESC, RX_AVAIL, RX_USED),
            (NET_TX_QUEUE as u32, TX_DESC, TX_AVAIL, TX_USED),
        ] {
            write_u32(&mut t, mem, &irq, REG_QUEUE_SEL, q_idx);
            write_u32(&mut t, mem, &irq, REG_QUEUE_NUM, u32::from(Q_SIZE));
            write_u32(&mut t, mem, &irq, REG_QUEUE_DESC_LOW, desc as u32);
            write_u32(&mut t, mem, &irq, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
            write_u32(&mut t, mem, &irq, REG_QUEUE_DRIVER_LOW, avail as u32);
            write_u32(
                &mut t,
                mem,
                &irq,
                REG_QUEUE_DRIVER_HIGH,
                (avail >> 32) as u32,
            );
            write_u32(&mut t, mem, &irq, REG_QUEUE_DEVICE_LOW, used as u32);
            write_u32(
                &mut t,
                mem,
                &irq,
                REG_QUEUE_DEVICE_HIGH,
                (used >> 32) as u32,
            );
            write_u32(&mut t, mem, &irq, REG_QUEUE_READY, 1);
            assert_eq!(read_u32(&mut t, REG_QUEUE_READY), 1);
        }

        write_u32(
            &mut t,
            mem,
            &irq,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
        assert!(t.is_active());
        (t, irq)
    }

    fn write_desc(
        mem: &GuestMemory,
        desc_base: u64,
        idx: u16,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        mem.write(GuestAddress(desc_base + u64::from(idx) * 16), &raw)
            .expect("write desc");
    }

    fn post_avail(mem: &GuestMemory, avail_base: u64, avail_idx: &mut u16, head: u16) {
        let slot = u64::from(*avail_idx % Q_SIZE);
        mem.store_u16(
            GuestAddress(avail_base + 4 + slot * 2),
            head,
            Ordering::Relaxed,
        )
        .expect("write avail ring");
        *avail_idx = avail_idx.wrapping_add(1);
        mem.store_u16(GuestAddress(avail_base + 2), *avail_idx, Ordering::Release)
            .expect("write avail idx");
    }

    fn pop_used(mem: &GuestMemory, used_base: u64, last_used: &mut u16) -> Option<(u16, u32)> {
        let used_idx = mem
            .load_u16(GuestAddress(used_base + 2), Ordering::Acquire)
            .expect("read used idx");
        if used_idx == *last_used {
            return None;
        }
        let slot = u64::from(*last_used % Q_SIZE);
        let elem_addr = GuestAddress(used_base + 4 + slot * 8);
        let id = mem.load_u32(elem_addr, Ordering::Relaxed).expect("read id") as u16;
        let len = mem
            .load_u32(GuestAddress(elem_addr.raw() + 4), Ordering::Relaxed)
            .expect("read len");
        *last_used = last_used.wrapping_add(1);
        Some((id, len))
    }

    fn make_switch() -> (Switch, Arc<InMemoryAliasDirectory>) {
        let transport: Arc<dyn TunnelTransport> = Arc::new(
            UdpTunnelTransport::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .expect("bind udp tunnel"),
        );
        let locations = Arc::new(InMemoryLocationDirectory::new());
        let aliases = Arc::new(InMemoryAliasDirectory::new());
        let upstream = Arc::new(MockUpstreamResolver::new());
        let clock = Arc::new(ManualClock::new(1_000));
        let cfg = SwitchConfig::new(1, 0, [0x11; 32], [0x22; 32]);
        let sw = Switch::new(
            cfg,
            transport,
            locations,
            aliases.clone(),
            upstream,
            clock,
            None,
        )
        .expect("Switch::new");
        (sw, aliases)
    }

    fn register_port(sw: &Switch, job_seq: u64, port: Arc<SharedMemNicPort>) -> Ipv6Addr {
        sw.register_sandbox(SandboxRegistration {
            job_id: JobId {
                shard: 0,
                sequence: job_seq,
            },
            tenant_id: 1,
            network_id: 42,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: port,
            imported_state: None,
        })
        .expect("register_sandbox")
    }

    #[test]
    fn config_validation_and_config_space() {
        let (_, backend) = ShmNicBackend::pair().expect("pair");
        let bad_zero = NetConfig {
            mac: [0; 6],
            ..NetConfig::default()
        };
        assert!(bad_zero.validate().is_err());

        let bad_mcast = NetConfig {
            mac: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
            ..NetConfig::default()
        };
        assert!(bad_mcast.validate().is_err());

        let bad_mtu = NetConfig {
            mtu: 67,
            ..NetConfig::default()
        };
        assert!(bad_mtu.validate().is_err());

        let bad_q = NetConfig {
            queue_size: 3,
            ..NetConfig::default()
        };
        assert!(bad_q.validate().is_err());

        let cfg = NetConfig {
            mac: [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee],
            mtu: 1420,
            queue_size: 64,
        };
        let mut dev = Net::new(backend, cfg).expect("Net::new");
        let mut raw = [0u8; 16];
        dev.read_config(0, &mut raw);
        assert_eq!(&raw[0..6], &cfg.mac);
        assert_eq!(u16::from_le_bytes([raw[6], raw[7]]), VIRTIO_NET_S_LINK_UP);
        assert_eq!(u16::from_le_bytes([raw[8], raw[9]]), 1);
        assert_eq!(u16::from_le_bytes([raw[10], raw[11]]), 1420);
        assert_eq!(&raw[12..16], &[0; 4]);

        // Writes to config space are ignored.
        dev.write_config(0, &[0xff; 12]);
        let mut after = [0u8; 12];
        dev.read_config(0, &mut after);
        assert_eq!(&after[0..6], &cfg.mac);
    }

    #[test]
    fn arp_and_ndp_shim_and_dad_suppression() {
        let mem = test_mem();
        let (_port, backend) = ShmNicBackend::pair().expect("pair");
        let cfg = NetConfig {
            mac: [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
            mtu: 1500,
            queue_size: Q_SIZE,
        };
        let dev = Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net::new");
        let (mut t, irq) = setup_transport(dev, &mem);

        let mut rx_avail = 0u16;
        let mut rx_used = 0u16;
        let mut tx_avail = 0u16;
        let mut tx_used = 0u16;

        // Post 2 RX buffers
        let rx0 = BUF_BASE;
        let rx1 = BUF_BASE + 2048;
        write_desc(&mem, RX_DESC, 0, rx0, 2048, VIRTQ_DESC_F_WRITE, 0);
        write_desc(&mem, RX_DESC, 1, rx1, 2048, VIRTQ_DESC_F_WRITE, 0);
        post_avail(&mem, RX_AVAIL, &mut rx_avail, 0);
        post_avail(&mem, RX_AVAIL, &mut rx_avail, 1);

        // 1. Send ARP Request for 100.64.0.1 from 100.64.0.2
        let mut arp_tx = vec![0u8; VIRTIO_NET_HDR_LEN + ARP_FRAME_LEN];
        arp_tx[12..18].copy_from_slice(&[0xff; 6]);
        arp_tx[18..24].copy_from_slice(&cfg.mac);
        arp_tx[24..26].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
        arp_tx[26..28].copy_from_slice(&1u16.to_be_bytes());
        arp_tx[28..30].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        arp_tx[30] = 6;
        arp_tx[31] = 4;
        arp_tx[32..34].copy_from_slice(&ARP_OPER_REQUEST.to_be_bytes());
        arp_tx[34..40].copy_from_slice(&cfg.mac);
        arp_tx[40..44].copy_from_slice(&[100, 64, 0, 2]);
        arp_tx[50..54].copy_from_slice(&[100, 64, 0, 1]);

        let tx0 = BUF_BASE + 8192;
        mem.write(GuestAddress(tx0), &arp_tx).expect("write arp tx");
        write_desc(&mem, TX_DESC, 0, tx0, arp_tx.len() as u32, 0, 0);
        post_avail(&mem, TX_AVAIL, &mut tx_avail, 0);
        write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);

        assert_eq!(pop_used(&mem, TX_USED, &mut tx_used), Some((0, 0)));
        let (rx_head, rx_len) = pop_used(&mem, RX_USED, &mut rx_used).expect("ARP reply");
        assert_eq!(rx_head, 0);
        assert_eq!(rx_len as usize, VIRTIO_NET_HDR_LEN + ARP_FRAME_LEN);
        let mut reply = vec![0u8; rx_len as usize];
        mem.read(GuestAddress(rx0), &mut reply).expect("read reply");
        assert_eq!(&reply[0..12], &[0u8; 12]);
        assert_eq!(&reply[12..18], &cfg.mac);
        assert_eq!(&reply[18..24], &GATEWAY_MAC);
        assert_eq!(&reply[24..26], &ETHERTYPE_ARP.to_be_bytes());
        assert_eq!(&reply[32..34], &ARP_OPER_REPLY.to_be_bytes());
        assert_eq!(&reply[34..40], &GATEWAY_MAC);
        assert_eq!(&reply[40..44], &[100, 64, 0, 1]);
        assert_eq!(&reply[44..50], &cfg.mac);
        assert_eq!(&reply[50..54], &[100, 64, 0, 2]);

        // 2. Send IPv6 DAD NS (src_ip == ::) -> MUST NOT reply!
        let target_ip = Ipv6Addr::new(0xfd00, 0x7276, 0x0002, 0, 0, 0, 0, 0x0053);
        let mut dad_ns = vec![0u8; VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + IPV6_HDR_LEN + 24];
        dad_ns[18..24].copy_from_slice(&cfg.mac);
        dad_ns[24..26].copy_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
        dad_ns[26] = 0x60;
        dad_ns[30..32].copy_from_slice(&24u16.to_be_bytes());
        dad_ns[32] = IPPROTO_ICMPV6;
        dad_ns[33] = 255;
        // src_ip = :: (already zero)
        dad_ns[50..66]
            .copy_from_slice(&Ipv6Addr::new(0xff02, 0, 0, 0, 0, 1, 0xff00, 0x53).octets());
        dad_ns[66] = ICMPV6_TYPE_NS;
        dad_ns[74..90].copy_from_slice(&target_ip.octets());

        mem.write(GuestAddress(tx0), &dad_ns).expect("write dad ns");
        write_desc(&mem, TX_DESC, 1, tx0, dad_ns.len() as u32, 0, 0);
        post_avail(&mem, TX_AVAIL, &mut tx_avail, 1);
        write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
        assert_eq!(pop_used(&mem, TX_USED, &mut tx_used), Some((1, 0)));
        assert_eq!(pop_used(&mem, RX_USED, &mut rx_used), None);

        // 3. Send non-DAD IPv6 NS -> MUST receive valid ICMPv6 NA with verified checksum
        let guest_ip = Ipv6Addr::new(0xfd00, 0x7276, 0, 0, 0, 0, 0, 0x000a);
        let mut ns = dad_ns.clone();
        ns[34..50].copy_from_slice(&guest_ip.octets());
        mem.write(GuestAddress(tx0), &ns).expect("write ns");
        write_desc(&mem, TX_DESC, 2, tx0, ns.len() as u32, 0, 0);
        post_avail(&mem, TX_AVAIL, &mut tx_avail, 2);
        write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
        assert_eq!(pop_used(&mem, TX_USED, &mut tx_used), Some((2, 0)));

        let (na_head, na_len) = pop_used(&mem, RX_USED, &mut rx_used).expect("NDP NA reply");
        assert_eq!(na_head, 1);
        assert_eq!(
            na_len as usize,
            VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + IPV6_HDR_LEN + ICMPV6_NA_LEN
        );
        let mut na = vec![0u8; na_len as usize];
        mem.read(GuestAddress(rx1), &mut na).expect("read na");
        assert_eq!(&na[12..18], &cfg.mac);
        assert_eq!(&na[18..24], &GATEWAY_MAC);
        assert_eq!(&na[24..26], &ETHERTYPE_IPV6.to_be_bytes());
        let v6 = &na[26..66];
        assert_eq!(v6[7], 255);
        assert_eq!(&v6[8..24], &target_ip.octets());
        assert_eq!(&v6[24..40], &guest_ip.octets());
        let icmp = &na[66..];
        assert_eq!(icmp[0], ICMPV6_TYPE_NA);
        assert_eq!(icmp[1], 0);
        assert_eq!(
            u32::from_be_bytes([icmp[4], icmp[5], icmp[6], icmp[7]]),
            ICMPV6_NA_FLAGS_RSO
        );
        assert_eq!(&icmp[8..24], &target_ip.octets());
        assert_eq!(&icmp[24..26], &[ICMPV6_OPT_TARGET_LLA, 1]);
        assert_eq!(&icmp[26..32], &GATEWAY_MAC);
        // Checksum over packet including checksum field must fold to 0xffff (so !sum == 0).
        assert_eq!(icmpv6_checksum(&v6[8..24], &v6[24..40], icmp), 0);
    }

    #[test]
    fn switch_dns_and_sandbox_to_sandbox_roundtrip() {
        let (sw, aliases) = make_switch();
        let (port_a, backend_a) = ShmNicBackend::pair().expect("pair A");
        let (port_b, backend_b) = ShmNicBackend::pair().expect("pair B");

        let ip_a = register_port(&sw, 1, port_a);
        let ip_b = register_port(&sw, 2, port_b);
        aliases.set_alias(
            1,
            0,
            42,
            "peer-b",
            JobId {
                shard: 0,
                sequence: 2,
            },
        );

        let mem_a = test_mem();
        let mem_b = test_mem();
        let cfg_a = NetConfig {
            mac: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a],
            mtu: 1500,
            queue_size: Q_SIZE,
        };
        let cfg_b = NetConfig {
            mac: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b],
            mtu: 1500,
            queue_size: Q_SIZE,
        };
        let (mut ta, irqa) = setup_transport(
            Net::new(Box::new(backend_a) as Box<dyn NetBackend>, cfg_a).expect("Net A"),
            &mem_a,
        );
        let (mut tb, irqb) = setup_transport(
            Net::new(Box::new(backend_b) as Box<dyn NetBackend>, cfg_b).expect("Net B"),
            &mem_b,
        );

        let mut rx_avail_a = 0u16;
        let mut rx_used_a = 0u16;
        let mut tx_avail_a = 0u16;
        let mut tx_used_a = 0u16;
        let mut rx_avail_b = 0u16;
        let mut rx_used_b = 0u16;

        // Post RX buffers on both A and B.
        write_desc(&mem_a, RX_DESC, 0, BUF_BASE, 2048, VIRTQ_DESC_F_WRITE, 0);
        post_avail(&mem_a, RX_AVAIL, &mut rx_avail_a, 0);
        write_desc(&mem_b, RX_DESC, 0, BUF_BASE, 2048, VIRTQ_DESC_F_WRITE, 0);
        post_avail(&mem_b, RX_AVAIL, &mut rx_avail_b, 0);

        // 1. Guest A sends IPv6 UDP DNS query for peer-b.rvisor.internal to Switch DNS proxy.
        let dns_query = build_dns_query(0x1234, "peer-b.rvisor.internal", DNS_TYPE_AAAA);
        let dns_ip = AddressConfig::default().dns_ipv6;
        let v6_dns = build_ipv6_udp_packet(ip_a, dns_ip, 53000, 53, &dns_query);

        let mut tx_frame = Vec::with_capacity(VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + v6_dns.len());
        tx_frame.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
        tx_frame.extend_from_slice(&GATEWAY_MAC);
        tx_frame.extend_from_slice(&cfg_a.mac);
        tx_frame.extend_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
        tx_frame.extend_from_slice(&v6_dns);

        let tx_buf = BUF_BASE + 8192;
        mem_a
            .write(GuestAddress(tx_buf), &tx_frame)
            .expect("write tx");
        write_desc(&mem_a, TX_DESC, 0, tx_buf, tx_frame.len() as u32, 0, 0);
        post_avail(&mem_a, TX_AVAIL, &mut tx_avail_a, 0);
        write_u32(
            &mut ta,
            &mem_a,
            &irqa,
            REG_QUEUE_NOTIFY,
            NET_TX_QUEUE as u32,
        );
        assert_eq!(pop_used(&mem_a, TX_USED, &mut tx_used_a), Some((0, 0)));

        // Switch processes DNS query and pushes reply to port_a's RX ring.
        assert!(sw.poll_once() > 0);
        ta.host_event(&mem_a, &irqa);

        let (head, len) = pop_used(&mem_a, RX_USED, &mut rx_used_a).expect("DNS reply");
        assert_eq!(head, 0);
        let mut rx_bytes = vec![0u8; len as usize];
        mem_a
            .read(GuestAddress(BUF_BASE), &mut rx_bytes)
            .expect("read rx");
        assert_eq!(&rx_bytes[12..18], &cfg_a.mac);
        assert_eq!(&rx_bytes[18..24], &GATEWAY_MAC);
        assert_eq!(&rx_bytes[24..26], &ETHERTYPE_IPV6.to_be_bytes());
        let parsed = parse_ip_packet(&rx_bytes[26..]).expect("parse DNS reply IPv6");
        assert_eq!(parsed.src_ip, IpAddr::V6(dns_ip));
        assert_eq!(parsed.dst_ip, IpAddr::V6(ip_a));
        // Reply payload contains ip_b's 16-byte AAAA record.
        assert!(rx_bytes[26..].windows(16).any(|w| w == ip_b.octets()));

        // 2. Guest A sends IPv6 UDP packet directly to Guest B through the Switch.
        let payload = b"hello-vivid-switch";
        let v6_msg = build_ipv6_udp_packet(ip_a, ip_b, 40000, 40001, payload);
        tx_frame.clear();
        tx_frame.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
        tx_frame.extend_from_slice(&GATEWAY_MAC);
        tx_frame.extend_from_slice(&cfg_a.mac);
        tx_frame.extend_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
        tx_frame.extend_from_slice(&v6_msg);

        mem_a
            .write(GuestAddress(tx_buf), &tx_frame)
            .expect("write tx2");
        write_desc(&mem_a, TX_DESC, 1, tx_buf, tx_frame.len() as u32, 0, 0);
        post_avail(&mem_a, TX_AVAIL, &mut tx_avail_a, 1);
        write_u32(
            &mut ta,
            &mem_a,
            &irqa,
            REG_QUEUE_NOTIFY,
            NET_TX_QUEUE as u32,
        );
        assert_eq!(pop_used(&mem_a, TX_USED, &mut tx_used_a), Some((1, 0)));

        assert!(sw.poll_once() > 0);
        tb.host_event(&mem_b, &irqb);

        let (head_b, len_b) = pop_used(&mem_b, RX_USED, &mut rx_used_b).expect("Guest B RX");
        assert_eq!(head_b, 0);
        let mut rx_b = vec![0u8; len_b as usize];
        mem_b
            .read(GuestAddress(BUF_BASE), &mut rx_b)
            .expect("read rx_b");
        assert_eq!(&rx_b[12..18], &cfg_b.mac);
        assert_eq!(&rx_b[18..24], &GATEWAY_MAC);
        let parsed_b = parse_ip_packet(&rx_b[26..]).expect("parse B IPv6");
        assert_eq!(parsed_b.src_ip, IpAddr::V6(ip_a));
        assert_eq!(parsed_b.dst_ip, IpAddr::V6(ip_b));
        assert!(rx_b[26..].ends_with(payload));
    }

    #[test]
    fn hostile_guest_inputs_and_oversized_rx_and_reset() {
        let mem = test_mem();
        let (port, backend) = ShmNicBackend::pair().expect("pair");
        let cfg = NetConfig {
            queue_size: Q_SIZE,
            ..NetConfig::default()
        };
        let (mut t, irq) = setup_transport(
            Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net"),
            &mem,
        );

        let mut rx_avail = 0u16;
        let mut rx_used = 0u16;
        let mut tx_avail = 0u16;
        let mut tx_used = 0u16;

        // Short TX frame (< 26 bytes) is dropped cleanly and returned to used ring.
        let tx_buf = BUF_BASE + 4096;
        mem.write(GuestAddress(tx_buf), &[0u8; 10])
            .expect("write short tx");
        write_desc(&mem, TX_DESC, 0, tx_buf, 10, 0, 0);
        post_avail(&mem, TX_AVAIL, &mut tx_avail, 0);
        write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
        assert!(t.is_active());
        assert_eq!(pop_used(&mem, TX_USED, &mut tx_used), Some((0, 0)));

        // Undersized RX buffer drops oversized frame cleanly without leaking descriptor or faulting.
        let mut ip_pkt = vec![0u8; 100];
        ip_pkt[0] = 0x45; // IPv4
        port.try_send(&NicFrame::new_ip(ip_pkt))
            .expect("enqueue rx");
        write_desc(&mem, RX_DESC, 0, BUF_BASE, 32, VIRTQ_DESC_F_WRITE, 0);
        post_avail(&mem, RX_AVAIL, &mut rx_avail, 0);
        t.host_event(&mem, &irq);
        assert!(t.is_active());
        assert_eq!(pop_used(&mem, RX_USED, &mut rx_used), Some((0, 0)));

        // Writable descriptor on TX queue faults the device -> STATUS_DEVICE_NEEDS_RESET.
        write_desc(&mem, TX_DESC, 1, tx_buf, 64, VIRTQ_DESC_F_WRITE, 0);
        post_avail(&mem, TX_AVAIL, &mut tx_avail, 1);
        write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
        assert!(!t.is_active());
        assert_ne!(read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET, 0);

        // Reset clears STATUS_DEVICE_NEEDS_RESET and internal state.
        write_u32(&mut t, &mem, &irq, REG_STATUS, 0);
        assert_eq!(read_u32(&mut t, REG_STATUS), 0);

        // Check config space still readable after reset.
        let mut mac = [0u8; 6];
        t.read(REG_CONFIG, &mut mac);
        assert_eq!(mac, cfg.mac);
    }

    #[test]
    fn readable_descriptor_on_rx_faults_device() {
        let mem = test_mem();
        let (port, backend) = ShmNicBackend::pair().expect("pair");
        let cfg = NetConfig {
            queue_size: Q_SIZE,
            ..NetConfig::default()
        };
        let (mut t, irq) = setup_transport(
            Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net"),
            &mem,
        );

        let mut rx_avail = 0u16;
        let mut ip_pkt = vec![0u8; 40];
        ip_pkt[0] = 0x45;
        port.try_send(&NicFrame::new_ip(ip_pkt))
            .expect("enqueue rx");
        // Readable descriptor (flags = 0) on RX queue must fault the device.
        write_desc(&mem, RX_DESC, 0, BUF_BASE, 256, 0, 0);
        post_avail(&mem, RX_AVAIL, &mut rx_avail, 0);
        t.host_event(&mem, &irq);
        assert!(!t.is_active());
        assert_ne!(read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET, 0);
    }
}
