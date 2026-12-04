use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::time::Duration;

use rvisor_kernel_net::wire::{NIC_FRAME_META_LEN, NIC_MAX_GSO_PAYLOAD_LEN, NicFrameMeta};
use rvisor_ring::{
    DEFAULT_SPIN_ITERS, PeerCred, RingConsumer, RingEndpoint, RingError, RingPair, RingProducer,
    SpinPolicy, StandbyRingConsumer, StandbyRingProducer, peer_cred, recv_all_fds, send_all_fds,
};

use crate::nic::{MAX_NIC_PAYLOAD_LEN, NicError, NicFrame, VirtNicFrameHeader};

use super::wire::{
    decode_shm_frame, decode_shm_frame_ref, encode_shm_frame_into, validate_nic_frame_meta,
    virt_header_from_meta,
};
use super::{
    SHM_NIC_HANDOVER_FD_COUNT, SHM_NIC_HANDOVER_LEN, SHM_NIC_HANDOVER_MAGIC,
    SHM_NIC_HANDOVER_VERSION, ShmNicError,
};

// ============================================================================
// Warden-Side `WardenShmNicHandle` + Split Halves + Blue-Green Standby Seam
// ============================================================================

/// Cloned file descriptors for zero-downtime blue-green warden standby attachment (Hazard S:D11.1).
///
/// Created by [`WardenShmNicHandle::try_clone_handover_fds`] without mutating `head`, `tail`, or
/// peer state bits. Pass to [`WardenShmNicHandle::attach_standby`] to create a read-only
/// [`StandbyWardenShmNic`].
#[derive(Debug)]
pub struct WardenShmHandoverFds {
    /// Shared-memory backing fd for the warden TX (warden -> switch) ring.
    pub tx_shm_fd: OwnedFd,
    /// Producer wakeup-receive fd for the warden TX ring.
    pub tx_wake_rx_fd: OwnedFd,
    /// Consumer wakeup-send fd for the warden TX ring.
    pub tx_wake_tx_fd: OwnedFd,
    /// Shared-memory backing fd for the warden RX (switch -> warden) ring.
    pub rx_shm_fd: OwnedFd,
    /// Consumer wakeup-receive fd for the warden RX ring.
    pub rx_wake_rx_fd: OwnedFd,
    /// Producer wakeup-send fd for the warden RX ring.
    pub rx_wake_tx_fd: OwnedFd,
    /// Cloned companion Unix domain socket connected to the worker switch.
    pub fd_sock: OwnedFd,
}

/// Exclusive TX half of a split [`WardenShmNicHandle`] (`Send`, zero locks).
#[derive(Debug)]
pub struct WardenShmTx {
    tx: RingProducer,
    scratch: Vec<u8>,
    next_seq: u64,
}

impl WardenShmTx {
    /// Non-blocking send of one [`NicFrame`] from the warden to the switch.
    ///
    /// Returns the monotonic TX frame sequence stamped into `header.seq`.
    pub fn tx_send(&mut self, frame: &NicFrame) -> Result<u64, ShmNicError> {
        let seq = self.next_seq;
        encode_shm_frame_into(frame, seq, &mut self.scratch)?;
        self.tx.try_push(&self.scratch)?;
        self.next_seq = seq.wrapping_add(1);
        Ok(seq)
    }

    /// Non-blocking send of a raw packet framed with [`NicFrameMeta`].
    pub fn tx_send_meta(&mut self, meta: NicFrameMeta, packet: &[u8]) -> Result<(), ShmNicError> {
        if packet.len() != meta.payload_len as usize {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "NicFrameMeta payload_len does not match packet length",
            )));
        }
        validate_nic_frame_meta(&meta)?;
        let hdr = meta
            .encode()
            .map_err(|_| ShmNicError::Ring(RingError::Protocol("invalid NicFrameMeta")))?;
        self.scratch.clear();
        self.scratch.reserve(NIC_FRAME_META_LEN + packet.len());
        self.scratch.extend_from_slice(&hdr);
        self.scratch.extend_from_slice(packet);
        self.tx.try_push(&self.scratch)?;
        Ok(())
    }

    /// Blocking send of a raw packet framed with [`NicFrameMeta`] using adaptive
    /// spin + `eventfd` wakeup up to `timeout`.
    pub fn send_meta_blocking(
        &mut self,
        meta: NicFrameMeta,
        packet: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), ShmNicError> {
        if packet.len() != meta.payload_len as usize {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "NicFrameMeta payload_len does not match packet length",
            )));
        }
        validate_nic_frame_meta(&meta)?;
        let hdr = meta
            .encode()
            .map_err(|_| ShmNicError::Ring(RingError::Protocol("invalid NicFrameMeta")))?;
        self.scratch.clear();
        self.scratch.reserve(NIC_FRAME_META_LEN + packet.len());
        self.scratch.extend_from_slice(&hdr);
        self.scratch.extend_from_slice(packet);
        self.tx.push_blocking(&self.scratch, timeout)?;
        Ok(())
    }

    /// Internal pump TX helper: sends `<= NIC_MAX_GSO_PAYLOAD_LEN` frames using 16-byte
    /// `NicFrameMeta` framing and `65_537..=MAX_NIC_PAYLOAD_LEN` GSO super-packets using 32-byte
    /// `VirtNicFrameHeader` framing (zero steady-state heap allocation), backing off cleanly via
    /// `push_blocking` when `RingError::Full` is encountered and `backpressure_timeout` is `Some`.
    pub(super) fn send_meta_or_wait(
        &mut self,
        meta: NicFrameMeta,
        packet: &[u8],
        backpressure_timeout: Option<Duration>,
    ) -> Result<(), ShmNicError> {
        if packet.len() != meta.payload_len as usize {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "NicFrameMeta payload_len does not match packet length",
            )));
        }

        let used_virt_header = if packet.len() <= NIC_MAX_GSO_PAYLOAD_LEN as usize {
            validate_nic_frame_meta(&meta)?;
            let hdr = meta
                .encode()
                .map_err(|_| ShmNicError::Ring(RingError::Protocol("invalid NicFrameMeta")))?;
            self.scratch.clear();
            self.scratch.reserve(NIC_FRAME_META_LEN + packet.len());
            self.scratch.extend_from_slice(&hdr);
            self.scratch.extend_from_slice(packet);
            false
        } else if packet.len() <= MAX_NIC_PAYLOAD_LEN {
            // Validate version, known flags, and GSO invariants via `NicFrameMeta::validate`.
            validate_nic_frame_meta(&NicFrameMeta {
                payload_len: 0,
                ..meta
            })?;
            let mut hdr = virt_header_from_meta(meta, packet);
            hdr.seq = self.next_seq;
            let hdr_bytes = hdr.encode()?;
            self.scratch.clear();
            self.scratch
                .reserve(VirtNicFrameHeader::WIRE_LEN + packet.len());
            self.scratch.extend_from_slice(&hdr_bytes);
            self.scratch.extend_from_slice(packet);
            true
        } else {
            return Err(ShmNicError::InvalidFrame(NicError::PayloadTooLarge(
                packet.len(),
            )));
        };

        let push_res = match self.tx.try_push(&self.scratch) {
            Ok(()) => Ok(()),
            Err(RingError::Full) => {
                if let Some(timeout) = backpressure_timeout {
                    self.tx.push_blocking(&self.scratch, Some(timeout))
                } else {
                    Err(RingError::Full)
                }
            }
            Err(err) => Err(err),
        };
        push_res?;
        if used_virt_header {
            self.next_seq = self.next_seq.wrapping_add(1);
        }
        Ok(())
    }

    /// Non-blocking batch send from the warden to the switch.
    ///
    /// Returns `Ok(n)` (`n >= 1`) when at least one frame was pushed, `Ok(0)` for an empty slice,
    /// or `Err(_)` if the very first frame could not be pushed.
    pub fn tx_send_batch(&mut self, frames: &[NicFrame]) -> Result<usize, ShmNicError> {
        if frames.is_empty() {
            return Ok(0);
        }
        let mut pushed = 0usize;
        for frame in frames {
            match self.tx_send(frame) {
                Ok(_) => pushed += 1,
                Err(err) if pushed > 0 && err.is_would_block() => break,
                Err(err) => {
                    if pushed > 0 {
                        return Ok(pushed);
                    }
                    return Err(err);
                }
            }
        }
        Ok(pushed)
    }

    /// Blocking send of one [`NicFrame`] using adaptive spin + `eventfd` wakeup up to `timeout`.
    pub fn send_blocking(
        &mut self,
        frame: &NicFrame,
        timeout: Option<Duration>,
    ) -> Result<u64, ShmNicError> {
        let seq = self.next_seq;
        encode_shm_frame_into(frame, seq, &mut self.scratch)?;
        self.tx.push_blocking(&self.scratch, timeout)?;
        self.next_seq = seq.wrapping_add(1);
        Ok(seq)
    }

    /// Monotonic TX ring byte offset (`head`).
    pub const fn tx_producer_idx(&self) -> u64 {
        self.tx.producer_idx()
    }

    /// Pollable `eventfd` / wakeup raw fd signaled when switch frees space in the TX ring.
    pub fn wake_raw_fd(&self) -> RawFd {
        self.tx.wake_raw_fd()
    }

    /// Borrowed view of the TX wakeup fd.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.tx.wake_fd()
    }

    /// Arm external `poll`/`epoll` backpressure wakeup notifications on [`Self::wake_raw_fd`].
    pub fn arm_wakeup(&self, min_free_bytes: usize) -> Result<bool, ShmNicError> {
        Ok(self.tx.arm_wakeup(min_free_bytes)?)
    }

    /// Disarm TX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_wakeup(&self) -> Result<(), ShmNicError> {
        Ok(self.tx.disarm_wakeup()?)
    }

    /// Configure adaptive busy-spin iterations for [`Self::send_blocking`].
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.tx.set_spin_iters(spin_iters);
    }

    /// TX ring capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.tx.capacity()
    }

    /// TX ring maximum wire message length in bytes.
    pub const fn max_msg_len(&self) -> u32 {
        self.tx.max_msg_len()
    }

    /// Close the TX ring and wake the switch.
    pub fn close(&self) {
        self.tx.close();
    }

    /// Returns `true` if either side closed the TX ring.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Exclusive RX half of a split [`WardenShmNicHandle`] (`Send`, zero locks).
#[derive(Debug)]
pub struct WardenShmRx {
    rx: RingConsumer,
    scratch: Vec<u8>,
}

impl WardenShmRx {
    /// Non-blocking pop of one [`NicFrame`] from the switch into an owned frame.
    pub fn try_recv(&mut self) -> Result<NicFrame, ShmNicError> {
        self.rx.try_pop(&mut self.scratch)?;
        decode_shm_frame(&self.scratch)
    }

    /// Zero-allocation non-blocking pop copying packet payload bytes into caller-provided
    /// `payload_out` and returning the decoded [`VirtNicFrameHeader`].
    pub fn try_recv_into(
        &mut self,
        payload_out: &mut Vec<u8>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        self.rx.try_pop(&mut self.scratch)?;
        let (header, payload) = decode_shm_frame_ref(&self.scratch)?;
        payload_out.clear();
        payload_out.extend_from_slice(payload);
        Ok(header)
    }

    /// Non-blocking batch receive of up to `max` frames from the switch.
    ///
    /// Returns `Ok(0)` when the ring is currently empty and still open. Returns
    /// `Err(ShmNicError::Ring(RingError::Closed))` only once all queued frames have been drained
    /// and the switch has closed.
    pub fn rx_recv_batch(
        &mut self,
        out: &mut Vec<NicFrame>,
        max: usize,
    ) -> Result<usize, ShmNicError> {
        if max == 0 {
            return Ok(0);
        }
        let mut popped = 0usize;
        while popped < max {
            match self.rx.try_pop(&mut self.scratch) {
                Ok(_) => {
                    let frame = decode_shm_frame(&self.scratch)?;
                    out.push(frame);
                    popped += 1;
                }
                Err(RingError::Empty) => break,
                Err(RingError::Closed) if popped > 0 => break,
                Err(err) => return Err(ShmNicError::Ring(err)),
            }
        }
        Ok(popped)
    }

    /// Blocking pop of one [`NicFrame`] using adaptive spin + `eventfd` wakeup up to `timeout`.
    pub fn recv_blocking(&mut self, timeout: Option<Duration>) -> Result<NicFrame, ShmNicError> {
        self.rx.pop_blocking(&mut self.scratch, timeout)?;
        decode_shm_frame(&self.scratch)
    }

    /// Zero-allocation blocking pop copying packet payload bytes into `payload_out`.
    pub fn recv_blocking_into(
        &mut self,
        payload_out: &mut Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        self.rx.pop_blocking(&mut self.scratch, timeout)?;
        let (header, payload) = decode_shm_frame_ref(&self.scratch)?;
        payload_out.clear();
        payload_out.extend_from_slice(payload);
        Ok(header)
    }

    /// Exact monotonic RX ring byte offset (`tail`) backed by [`RingConsumer::consumer_idx`].
    ///
    /// Publish this value when freezing the warden for live migration and pass it directly to
    /// [`crate::Switch::begin_move_out`] / [`SharedMemNicPort::drain_rx_from`].
    pub const fn rx_consumer_idx(&self) -> u64 {
        self.rx.consumer_idx()
    }

    /// Pollable `eventfd` / wakeup raw fd signaled when the switch enqueues RX frames.
    pub fn wake_raw_fd(&self) -> RawFd {
        self.rx.wake_raw_fd()
    }

    /// Borrowed view of the RX wakeup fd.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.rx.wake_fd()
    }

    /// Arm external `poll`/`epoll` wakeup notifications for incoming RX frames.
    pub fn arm_wakeup(&self) -> Result<bool, ShmNicError> {
        Ok(self.rx.arm_wakeup()?)
    }

    /// Disarm RX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_wakeup(&self) -> Result<(), ShmNicError> {
        Ok(self.rx.disarm_wakeup()?)
    }

    /// Configure adaptive busy-spin iterations for [`Self::recv_blocking`].
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.rx.set_spin_iters(spin_iters);
    }

    /// RX ring capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.rx.capacity()
    }

    /// RX ring maximum wire message length in bytes.
    pub const fn max_msg_len(&self) -> u32 {
        self.rx.max_msg_len()
    }

    /// Close the RX ring and wake the switch.
    pub fn close(&self) {
        self.rx.close();
    }

    /// Returns `true` if either side closed the RX ring.
    pub fn is_closed(&self) -> bool {
        self.rx.is_closed()
    }
}

/// Warden-side shared-memory virtual NIC handle paired with a [`SharedMemNicPort`].
///
/// Owns lock-free SPSC `tx: RingProducer` (warden -> switch) and `rx: RingConsumer`
/// (switch -> warden) endpoints plus the companion Unix domain socket for `SO_PEERCRED` and
/// `SCM_RIGHTS`. Use [`Self::split`] to drive TX and RX concurrently on separate threads.
#[derive(Debug)]
pub struct WardenShmNicHandle {
    tx: WardenShmTx,
    rx: WardenShmRx,
    fd_sock: OwnedFd,
}

impl WardenShmNicHandle {
    /// Attach to a switch-created shared-memory NIC ring pair over Unix domain socket `sock`
    /// (`SCM_RIGHTS` handshake via [`RingPair::attach_from_peer`]) with default adaptive spin.
    pub fn attach_from_peer_default(sock: impl AsFd) -> Result<Self, ShmNicError> {
        Self::attach_from_peer(sock, DEFAULT_SPIN_ITERS)
    }

    /// Attach to a switch-created shared-memory NIC ring pair over Unix domain socket `sock` with
    /// custom adaptive `spin_iters`.
    pub fn attach_from_peer(sock: impl AsFd, spin_iters: u32) -> Result<Self, ShmNicError> {
        let ep = RingPair::attach_from_peer(sock, SpinPolicy::Iters(spin_iters))?;
        if (ep.tx().max_msg_len() as usize) < VirtNicFrameHeader::WIRE_LEN
            || (ep.rx().max_msg_len() as usize) < VirtNicFrameHeader::WIRE_LEN
        {
            return Err(ShmNicError::InvalidConfig(
                "attached NIC ring max_msg_len is smaller than VirtNicFrameHeader::WIRE_LEN",
            ));
        }
        Ok(Self::from_endpoint(ep))
    }

    /// Wrap an already-attached warden-side [`RingEndpoint`] (`tx` = warden -> switch,
    /// `rx` = switch -> warden).
    pub fn from_endpoint(endpoint: RingEndpoint) -> Self {
        let (tx, rx, fd_sock) = endpoint.split();
        Self::from_parts(tx, rx, fd_sock)
    }

    /// Construct from raw `rvisor-ring` endpoints and companion socket.
    pub fn from_parts(tx: RingProducer, rx: RingConsumer, fd_sock: OwnedFd) -> Self {
        Self {
            tx: WardenShmTx {
                tx,
                scratch: Vec::new(),
                next_seq: 0,
            },
            rx: WardenShmRx {
                rx,
                scratch: Vec::new(),
            },
            fd_sock,
        }
    }

    /// Split into independent `(WardenShmTx, WardenShmRx, OwnedFd)` halves for concurrent
    /// multi-threaded TX and RX processing without locking.
    pub fn split(self) -> (WardenShmTx, WardenShmRx, OwnedFd) {
        (self.tx, self.rx, self.fd_sock)
    }

    /// Recombine previously split halves into a [`WardenShmNicHandle`].
    pub fn from_split(tx: WardenShmTx, rx: WardenShmRx, fd_sock: OwnedFd) -> Self {
        Self { tx, rx, fd_sock }
    }

    /// Query kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the companion Unix
    /// domain socket.
    pub fn peer_cred(&self) -> Result<PeerCred, ShmNicError> {
        Ok(peer_cred(self.fd_sock.as_fd())?)
    }

    /// Return a borrowed view of the companion Unix domain socket.
    pub fn fd_sock(&self) -> BorrowedFd<'_> {
        self.fd_sock.as_fd()
    }

    /// Return the raw file descriptor of the companion Unix domain socket.
    pub fn fd_sock_raw_fd(&self) -> RawFd {
        self.fd_sock.as_raw_fd()
    }

    /// Return the pollable `eventfd` / wakeup raw fd for incoming RX frames (switch -> warden).
    pub fn rx_wake_raw_fd(&self) -> RawFd {
        self.rx.wake_raw_fd()
    }

    /// Return the pollable `eventfd` / wakeup raw fd for outgoing TX backpressure relief.
    pub fn tx_wake_raw_fd(&self) -> RawFd {
        self.tx.wake_raw_fd()
    }

    /// Borrowed view of the RX wakeup fd.
    pub fn rx_wake_fd(&self) -> BorrowedFd<'_> {
        self.rx.wake_fd()
    }

    /// Borrowed view of the TX wakeup fd.
    pub fn tx_wake_fd(&self) -> BorrowedFd<'_> {
        self.tx.wake_fd()
    }

    /// Arm external `poll`/`epoll` wakeup notifications for incoming RX frames.
    pub fn arm_rx_wakeup(&self) -> Result<bool, ShmNicError> {
        self.rx.arm_wakeup()
    }

    /// Disarm RX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_rx_wakeup(&self) -> Result<(), ShmNicError> {
        self.rx.disarm_wakeup()
    }

    /// Arm external `poll`/`epoll` wakeup notifications for TX backpressure relief.
    pub fn arm_tx_wakeup(&self, min_free_bytes: usize) -> Result<bool, ShmNicError> {
        self.tx.arm_wakeup(min_free_bytes)
    }

    /// Disarm TX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_tx_wakeup(&self) -> Result<(), ShmNicError> {
        self.tx.disarm_wakeup()
    }

    /// Configure adaptive busy-spin iterations on both TX and RX rings.
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.tx.set_spin_iters(spin_iters);
        self.rx.set_spin_iters(spin_iters);
    }

    /// Non-blocking send of one [`NicFrame`] to the switch.
    pub fn tx_send(&mut self, frame: &NicFrame) -> Result<u64, ShmNicError> {
        self.tx.tx_send(frame)
    }

    /// Non-blocking send of a packet framed with [`NicFrameMeta`].
    pub fn tx_send_meta(&mut self, meta: NicFrameMeta, packet: &[u8]) -> Result<(), ShmNicError> {
        self.tx.tx_send_meta(meta, packet)
    }

    /// Blocking send of a packet framed with [`NicFrameMeta`] using adaptive spin +
    /// `eventfd` wakeup.
    pub fn send_meta_blocking(
        &mut self,
        meta: NicFrameMeta,
        packet: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), ShmNicError> {
        self.tx.send_meta_blocking(meta, packet, timeout)
    }

    /// Non-blocking batch send of frames to the switch.
    pub fn tx_send_batch(&mut self, frames: &[NicFrame]) -> Result<usize, ShmNicError> {
        self.tx.tx_send_batch(frames)
    }

    /// Blocking send of one [`NicFrame`] to the switch with adaptive spin + `eventfd` wakeup.
    pub fn send_blocking(
        &mut self,
        frame: &NicFrame,
        timeout: Option<Duration>,
    ) -> Result<u64, ShmNicError> {
        self.tx.send_blocking(frame, timeout)
    }

    /// Non-blocking receive of one [`NicFrame`] from the switch.
    pub fn try_recv(&mut self) -> Result<NicFrame, ShmNicError> {
        self.rx.try_recv()
    }

    /// Zero-allocation non-blocking receive copying payload into `payload_out`.
    pub fn try_recv_into(
        &mut self,
        payload_out: &mut Vec<u8>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        self.rx.try_recv_into(payload_out)
    }

    /// Non-blocking batch receive of up to `max` frames from the switch.
    pub fn rx_recv_batch(
        &mut self,
        out: &mut Vec<NicFrame>,
        max: usize,
    ) -> Result<usize, ShmNicError> {
        self.rx.rx_recv_batch(out, max)
    }

    /// Blocking receive of one [`NicFrame`] from the switch with adaptive spin + `eventfd` wakeup.
    pub fn recv_blocking(&mut self, timeout: Option<Duration>) -> Result<NicFrame, ShmNicError> {
        self.rx.recv_blocking(timeout)
    }

    /// Zero-allocation blocking receive copying payload into `payload_out`.
    pub fn recv_blocking_into(
        &mut self,
        payload_out: &mut Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        self.rx.recv_blocking_into(payload_out, timeout)
    }

    /// Exact monotonic RX ring byte offset (`tail`) backed by [`RingConsumer::consumer_idx`].
    ///
    /// Pass this exact value to [`crate::Switch::begin_move_out`] /
    /// [`SharedMemNicPort::drain_rx_from`] when freezing the warden during live migration so zero
    /// frames are dropped or double-delivered.
    pub const fn rx_consumer_idx(&self) -> u64 {
        self.rx.rx_consumer_idx()
    }

    /// Monotonic TX ring byte offset (`head`) backed by [`RingProducer::producer_idx`].
    pub const fn tx_producer_idx(&self) -> u64 {
        self.tx.tx_producer_idx()
    }

    /// TX ring capacity in bytes.
    pub const fn tx_capacity(&self) -> u32 {
        self.tx.capacity()
    }

    /// TX ring maximum wire message length in bytes.
    pub const fn tx_max_msg_len(&self) -> u32 {
        self.tx.max_msg_len()
    }

    /// RX ring capacity in bytes.
    pub const fn rx_capacity(&self) -> u32 {
        self.rx.capacity()
    }

    /// RX ring maximum wire message length in bytes.
    pub const fn rx_max_msg_len(&self) -> u32 {
        self.rx.max_msg_len()
    }

    /// Close both TX and RX rings, waking any blocked switch operations.
    pub fn close(&self) {
        self.tx.close();
        self.rx.close();
    }

    /// Returns `true` if either direction of the ring pair is closed.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed() || self.rx.is_closed()
    }

    // ------------------------------------------------------------------------
    // Blue-Green Warden Upgrade Standby Seam (Hazard S:D11.1)
    // ------------------------------------------------------------------------

    /// Clone all 7 descriptors (TX ring, RX ring, companion socket) for standby attachment
    /// WITHOUT modifying shared-memory `head`, `tail`, or peer state flags.
    pub fn try_clone_handover_fds(&self) -> Result<WardenShmHandoverFds, ShmNicError> {
        let (tx_shm_fd, tx_wake_rx_fd, tx_wake_tx_fd) = self.tx.tx.try_clone_handover_fds()?;
        let (rx_shm_fd, rx_wake_rx_fd, rx_wake_tx_fd) = self.rx.rx.try_clone_handover_fds()?;
        let fd_sock = self.fd_sock.try_clone()?;
        Ok(WardenShmHandoverFds {
            tx_shm_fd,
            tx_wake_rx_fd,
            tx_wake_tx_fd,
            rx_shm_fd,
            rx_wake_rx_fd,
            rx_wake_tx_fd,
            fd_sock,
        })
    }

    /// Send a blue-green standby handover bundle over Unix domain socket `sock` (`SCM_RIGHTS`)
    /// without disturbing the live ring pair.
    ///
    /// Pair on the standby warden process with [`Self::attach_standby_from_peer`].
    pub fn send_handover_to_standby(&self, sock: impl AsFd) -> Result<(), ShmNicError> {
        let fds = self.try_clone_handover_fds()?;
        let mut payload = [0u8; SHM_NIC_HANDOVER_LEN];
        payload[0..4].copy_from_slice(&SHM_NIC_HANDOVER_MAGIC);
        payload[4..6].copy_from_slice(&SHM_NIC_HANDOVER_VERSION.to_le_bytes());
        payload[6..8].copy_from_slice(&0u16.to_le_bytes());
        payload[8..12].copy_from_slice(&self.tx.capacity().to_le_bytes());
        payload[12..16].copy_from_slice(&self.tx.max_msg_len().to_le_bytes());
        payload[16..20].copy_from_slice(&self.rx.capacity().to_le_bytes());
        payload[20..24].copy_from_slice(&self.rx.max_msg_len().to_le_bytes());

        let borrowed = [
            fds.tx_shm_fd.as_fd(),
            fds.tx_wake_rx_fd.as_fd(),
            fds.tx_wake_tx_fd.as_fd(),
            fds.rx_shm_fd.as_fd(),
            fds.rx_wake_rx_fd.as_fd(),
            fds.rx_wake_tx_fd.as_fd(),
            fds.fd_sock.as_fd(),
        ];
        send_all_fds(sock, &payload, &borrowed)?;
        Ok(())
    }

    /// Attach a standby warden handle to a live ring pair WITHOUT mutating `head`, `tail`, or peer
    /// state bits (Hazard S:D11.1).
    ///
    /// Dropping the returned [`StandbyWardenShmNic`] before [`StandbyWardenShmNic::commit`] leaves
    /// the active warden's rings completely untouched.
    pub fn attach_standby(
        fds: WardenShmHandoverFds,
        spin_iters: u32,
    ) -> Result<StandbyWardenShmNic, ShmNicError> {
        let tx = RingProducer::attach_standby(
            fds.tx_shm_fd,
            fds.tx_wake_rx_fd,
            fds.tx_wake_tx_fd,
            SpinPolicy::Iters(spin_iters),
        )?;
        let rx = RingConsumer::attach_standby(
            fds.rx_shm_fd,
            fds.rx_wake_rx_fd,
            fds.rx_wake_tx_fd,
            SpinPolicy::Iters(spin_iters),
        )?;
        Ok(StandbyWardenShmNic {
            tx,
            rx,
            fd_sock: fds.fd_sock,
        })
    }

    /// Receive a blue-green standby handover bundle over Unix domain socket `sock` (`SCM_RIGHTS`)
    /// and attach in read-only standby mode without mutating `head`, `tail`, or peer state bits.
    pub fn attach_standby_from_peer(
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<StandbyWardenShmNic, ShmNicError> {
        let (payload, fds) = recv_all_fds(sock, SHM_NIC_HANDOVER_LEN, SHM_NIC_HANDOVER_FD_COUNT)?;
        if payload.len() != SHM_NIC_HANDOVER_LEN {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "unexpected standby handover payload length",
            )));
        }
        if fds.len() != SHM_NIC_HANDOVER_FD_COUNT {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "unexpected standby handover fd count",
            )));
        }
        if payload[0..4] != SHM_NIC_HANDOVER_MAGIC {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "invalid standby handover magic",
            )));
        }
        let version = u16::from_le_bytes([payload[4], payload[5]]);
        if version != SHM_NIC_HANDOVER_VERSION {
            return Err(ShmNicError::Ring(RingError::UnsupportedVersion {
                found: version,
                min: SHM_NIC_HANDOVER_VERSION,
                max: SHM_NIC_HANDOVER_VERSION,
            }));
        }
        let flags = u16::from_le_bytes([payload[6], payload[7]]);
        if flags != 0 {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "non-zero reserved standby handover flags",
            )));
        }
        let tx_cap = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
        let tx_max = u32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]);
        let rx_cap = u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
        let rx_max = u32::from_le_bytes([payload[20], payload[21], payload[22], payload[23]]);

        let mut iter = fds.into_iter();
        let handover = WardenShmHandoverFds {
            tx_shm_fd: iter.next().unwrap(),
            tx_wake_rx_fd: iter.next().unwrap(),
            tx_wake_tx_fd: iter.next().unwrap(),
            rx_shm_fd: iter.next().unwrap(),
            rx_wake_rx_fd: iter.next().unwrap(),
            rx_wake_tx_fd: iter.next().unwrap(),
            fd_sock: iter.next().unwrap(),
        };

        let standby = Self::attach_standby(handover, spin_iters)?;
        if standby.tx_capacity() != tx_cap || standby.tx_max_msg_len() != tx_max {
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "standby TX ring header does not match handover metadata",
            )));
        }
        if standby.rx_capacity() != rx_cap || standby.rx_max_msg_len() != rx_max {
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "standby RX ring header does not match handover metadata",
            )));
        }
        Ok(standby)
    }

    /// Retire this active warden handle during a planned blue-green upgrade WITHOUT setting the
    /// shared `CLOSED` flags on either ring, so a committed [`StandbyWardenShmNic`] can take over
    /// seamlessly with zero dropped or duplicated packets.
    pub fn detach_for_handover(self) {
        self.tx.tx.detach_for_handover();
        self.rx.rx.detach_for_handover();
    }
}

/// Read-only standby warden NIC handle attached to a live shared-memory ring pair (Hazard S:D11.1).
///
/// Dropping before [`Self::commit`] performs ZERO writes to shared memory and does NOT set
/// `STATE_CLOSED`, leaving the active warden's rings completely untouched on upgrade rollback.
#[derive(Debug)]
pub struct StandbyWardenShmNic {
    tx: StandbyRingProducer,
    rx: StandbyRingConsumer,
    fd_sock: OwnedFd,
}

impl StandbyWardenShmNic {
    /// Activate this standby warden after the previous warden has retired via
    /// [`WardenShmNicHandle::detach_for_handover`], re-reading and validating the latest live
    /// `head`/`tail` cursors from shared memory.
    pub fn commit(self) -> Result<WardenShmNicHandle, ShmNicError> {
        let tx = self.tx.commit()?;
        let rx = match self.rx.commit() {
            Ok(consumer) => consumer,
            Err(err) => {
                tx.detach_for_handover();
                return Err(err.into());
            }
        };
        Ok(WardenShmNicHandle::from_parts(tx, rx, self.fd_sock))
    }

    /// TX ring capacity in bytes.
    pub const fn tx_capacity(&self) -> u32 {
        self.tx.capacity()
    }

    /// TX ring maximum wire message length in bytes.
    pub const fn tx_max_msg_len(&self) -> u32 {
        self.tx.max_msg_len()
    }

    /// RX ring capacity in bytes.
    pub const fn rx_capacity(&self) -> u32 {
        self.rx.capacity()
    }

    /// RX ring maximum wire message length in bytes.
    pub const fn rx_max_msg_len(&self) -> u32 {
        self.rx.max_msg_len()
    }

    /// Query kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the companion Unix
    /// domain socket.
    pub fn peer_cred(&self) -> Result<PeerCred, ShmNicError> {
        Ok(peer_cred(self.fd_sock.as_fd())?)
    }
}
