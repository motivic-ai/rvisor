use std::fmt;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_ring::{
    FRAME_ALIGN, PeerCred, RingConfig, RingConsumer, RingEndpoint, RingError, RingPair,
    RingPairConfig, RingProducer, SpinPolicy, StandbyRingConsumer, StandbyRingProducer, peer_cred,
    recv_all_fds, send_all_fds,
};

use crate::nic::{NicError, NicFrame, NicPort, TxWake, VirtNicFrameHeader};

use super::warden::WardenShmNicHandle;
use super::wire::{
    decode_shm_frame, decode_shm_frame_ref, encode_shm_frame_into, map_shm_err_to_nic_err,
    validate_nic_pair_config,
};
use super::{
    SHM_NIC_HANDOVER_FD_COUNT, SWITCH_SHM_HANDOVER_MAGIC, SWITCH_SHM_HANDOVER_VERSION, ShmNicError,
    default_shm_nic_pair_config,
};

// ============================================================================
// Switch-Side `SharedMemNicPort` (implements `NicPort`)
// ============================================================================

/// Snapshot of counters maintained by [`SharedMemNicPort`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SharedMemNicStats {
    /// Total RX frames successfully pushed to the warden ring.
    pub rx_enqueued_frames: u64,
    /// Total RX frames rejected/dropped (ring full, oversized, invalid, or closed).
    pub rx_dropped_frames: u64,
    /// Total valid TX frames dequeued from the warden ring.
    pub tx_dequeued_frames: u64,
    /// Total malformed TX frames safely dropped without panicking.
    pub malformed_tx_frames: u64,
    /// Total underlying ring corruption/protocol errors observed.
    pub ring_errors: u64,
}

struct RxProducerState {
    producer: Option<RingProducer>,
    scratch: Vec<u8>,
    next_seq: u64,
    drained_up_to: u64,
}

struct TxConsumerState {
    consumer: Option<RingConsumer>,
    scratch: Vec<u8>,
    /// Set once `try_pop` reports the ring closed or corrupted, or after `detach_for_handover`:
    /// it never yields again.
    dead: bool,
}

/// Switch-side shared-memory virtual NIC port implementing [`NicPort`].
///
/// Direction mapping:
/// - **RX** (Switch -> Warden): backed by `rvisor_ring::RingProducer` (`to_warden`).
///   - [`NicPort::rx_producer_idx`] returns the exact monotonic ring byte offset (`head`).
///   - [`NicPort::drain_rx_from`] uses [`RingProducer::drain_unconsumed_from`] to extract every
///     unconsumed frame after the frozen warden's published `rx_consumer_idx` byte offset.
/// - **TX** (Warden -> Switch): backed by `rvisor_ring::RingConsumer` (`from_warden`).
///
/// Separate per-direction locks keep TX dequeue and RX enqueue free of cross-direction contention
/// while satisfying `NicPort: Send + Sync`.
pub struct SharedMemNicPort {
    to_warden: Mutex<RxProducerState>,
    from_warden: Mutex<TxConsumerState>,
    fd_sock: OwnedFd,
    rx_wake_raw_fd: RawFd,
    tx_wake_raw_fd: RawFd,
    rx_capacity: u32,
    rx_max_msg_len: u32,
    tx_capacity: u32,
    tx_max_msg_len: u32,
    published_rx_consumer_idx: AtomicU64,
    rx_enqueued_frames: AtomicU64,
    rx_dropped_frames: AtomicU64,
    tx_dequeued_frames: AtomicU64,
    malformed_tx_frames: AtomicU64,
    ring_errors: AtomicU64,
}

impl fmt::Debug for SharedMemNicPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedMemNicPort")
            .field("rx_capacity", &self.rx_capacity)
            .field("rx_max_msg_len", &self.rx_max_msg_len)
            .field("tx_capacity", &self.tx_capacity)
            .field("tx_max_msg_len", &self.tx_max_msg_len)
            .field("rx_wake_raw_fd", &self.rx_wake_raw_fd)
            .field("tx_wake_raw_fd", &self.tx_wake_raw_fd)
            .finish()
    }
}

impl SharedMemNicPort {
    /// Create a locally paired `(SharedMemNicPort, WardenShmNicHandle)` using
    /// [`default_shm_nic_pair_config`] (512 KiB per direction, full 64 KiB TCP GSO + IPv6/TCP
    /// header headroom).
    pub fn pair() -> Result<(Self, WardenShmNicHandle), ShmNicError> {
        Self::pair_with_config(default_shm_nic_pair_config())
    }

    /// Create a locally paired `(SharedMemNicPort, WardenShmNicHandle)` using symmetric
    /// [`RingConfig`] for both RX and TX directions.
    pub fn pair_with_ring_config(
        cfg: RingConfig,
    ) -> Result<(Self, WardenShmNicHandle), ShmNicError> {
        Self::pair_with_config(RingPairConfig::symmetric(cfg))
    }

    /// Create a locally paired `(SharedMemNicPort, WardenShmNicHandle)` with custom directional
    /// ring configuration (`req` = switch -> warden RX, `resp` = warden -> switch TX).
    pub fn pair_with_config(
        cfg: RingPairConfig,
    ) -> Result<(Self, WardenShmNicHandle), ShmNicError> {
        validate_nic_pair_config(&cfg)?;
        let (switch_ep, warden_ep) = RingPair::create(cfg)?;
        Ok((
            Self::from_endpoint(switch_ep),
            WardenShmNicHandle::from_endpoint(warden_ep),
        ))
    }

    /// Create the shared-memory NIC ring pair and send the warden's 6 file descriptors over a
    /// connected Unix domain socket (`SCM_RIGHTS`) using [`default_shm_nic_pair_config`].
    ///
    /// Pair on the warden process with [`WardenShmNicHandle::attach_from_peer_default`] or
    /// [`WardenShmNicHandle::attach_from_peer`].
    pub fn send_to_peer_default(sock: impl AsFd) -> Result<Self, ShmNicError> {
        Self::send_to_peer(sock, default_shm_nic_pair_config())
    }

    /// Create the shared-memory NIC ring pair with custom `cfg` and transfer the warden's
    /// descriptors over `sock` via [`RingPair::send_to_peer`].
    pub fn send_to_peer(sock: impl AsFd, cfg: RingPairConfig) -> Result<Self, ShmNicError> {
        validate_nic_pair_config(&cfg)?;
        let switch_ep = RingPair::send_to_peer(sock, cfg)?;
        Ok(Self::from_endpoint(switch_ep))
    }

    /// Wrap an already-established switch-side [`RingEndpoint`] (`tx` = switch -> warden RX,
    /// `rx` = warden -> switch TX).
    pub fn from_endpoint(endpoint: RingEndpoint) -> Self {
        let (to_warden, from_warden, fd_sock) = endpoint.split();
        Self::from_parts(to_warden, from_warden, fd_sock, 0, 0)
    }

    fn from_parts(
        to_warden: RingProducer,
        from_warden: RingConsumer,
        fd_sock: OwnedFd,
        next_seq: u64,
        drained_up_to: u64,
    ) -> Self {
        let rx_wake_raw_fd = to_warden.wake_raw_fd();
        let tx_wake_raw_fd = from_warden.wake_raw_fd();
        let rx_capacity = to_warden.capacity();
        let rx_max_msg_len = to_warden.max_msg_len();
        let tx_capacity = from_warden.capacity();
        let tx_max_msg_len = from_warden.max_msg_len();

        Self {
            to_warden: Mutex::new(RxProducerState {
                producer: Some(to_warden),
                scratch: Vec::new(),
                next_seq,
                drained_up_to,
            }),
            from_warden: Mutex::new(TxConsumerState {
                consumer: Some(from_warden),
                scratch: Vec::new(),
                dead: false,
            }),
            fd_sock,
            rx_wake_raw_fd,
            tx_wake_raw_fd,
            rx_capacity,
            rx_max_msg_len,
            tx_capacity,
            tx_max_msg_len,
            published_rx_consumer_idx: AtomicU64::new(drained_up_to),
            rx_enqueued_frames: AtomicU64::new(0),
            rx_dropped_frames: AtomicU64::new(0),
            tx_dequeued_frames: AtomicU64::new(0),
            malformed_tx_frames: AtomicU64::new(0),
            ring_errors: AtomicU64::new(0),
        }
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

    /// Return the pollable `eventfd` / wakeup raw fd for the **sandbox RX** ring (signaled by the
    /// warden when RX ring space frees up or the warden closes).
    pub const fn rx_wake_raw_fd(&self) -> RawFd {
        self.rx_wake_raw_fd
    }

    /// Return the pollable `eventfd` / wakeup raw fd for the **sandbox TX** ring (signaled by the
    /// warden when outbound TX frames arrive or the warden closes).
    pub const fn tx_wake_raw_fd(&self) -> RawFd {
        self.tx_wake_raw_fd
    }

    /// Arm external `poll`/`epoll` wakeup notifications for incoming TX frames on
    /// [`Self::tx_wake_raw_fd`].
    pub fn arm_tx_wakeup(&self) -> Result<bool, ShmNicError> {
        let state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(consumer) = state.consumer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(consumer.arm_wakeup()?)
    }

    /// Disarm TX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_tx_wakeup(&self) -> Result<(), ShmNicError> {
        let state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(consumer) = state.consumer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(consumer.disarm_wakeup()?)
    }

    /// Arm external `poll`/`epoll` wakeup notifications for RX backpressure relief on
    /// [`Self::rx_wake_raw_fd`].
    pub fn arm_rx_wakeup(&self, min_free_bytes: usize) -> Result<bool, ShmNicError> {
        let state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(producer) = state.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(producer.arm_wakeup(min_free_bytes)?)
    }

    /// Disarm RX backpressure wakeup notifications and drain any pending wakeup event.
    pub fn disarm_rx_wakeup(&self) -> Result<(), ShmNicError> {
        let state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(producer) = state.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(producer.disarm_wakeup()?)
    }

    /// Configure adaptive busy-spin iterations before sleeping in `poll(2)` on blocking calls.
    pub fn set_spin_iters(&self, spin_iters: u32) {
        {
            let mut rx = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(producer) = rx.producer.as_mut() {
                producer.set_spin_iters(spin_iters);
            }
        }
        {
            let mut tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(consumer) = tx.consumer.as_mut() {
                consumer.set_spin_iters(spin_iters);
            }
        }
    }

    /// Capacity (bytes) of the RX (switch -> warden) ring.
    pub const fn rx_capacity(&self) -> u32 {
        self.rx_capacity
    }

    /// Maximum wire message length (bytes) of the RX (switch -> warden) ring.
    pub const fn rx_max_msg_len(&self) -> u32 {
        self.rx_max_msg_len
    }

    /// Capacity (bytes) of the TX (warden -> switch) ring.
    pub const fn tx_capacity(&self) -> u32 {
        self.tx_capacity
    }

    /// Maximum wire message length (bytes) of the TX (warden -> switch) ring.
    pub const fn tx_max_msg_len(&self) -> u32 {
        self.tx_max_msg_len
    }

    /// Non-blocking single-frame push on the RX (switch -> warden) ring.
    ///
    /// Returns the RX ring byte cursor immediately BEFORE pushing this frame.
    pub fn try_send(&self, frame: &NicFrame) -> Result<u64, ShmNicError> {
        let mut state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let RxProducerState {
            producer,
            scratch,
            next_seq,
            ..
        } = &mut *state;

        let Some(producer) = producer.as_mut() else {
            self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Err(ShmNicError::Ring(RingError::Closed));
        };

        let before = producer.producer_idx();
        let seq = *next_seq;
        if let Err(err) = encode_shm_frame_into(frame, seq, scratch) {
            self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
        match producer.try_push(scratch) {
            Ok(()) => {
                *next_seq = seq.wrapping_add(1);
                self.rx_enqueued_frames.fetch_add(1, Ordering::Relaxed);
                Ok(before)
            }
            Err(err) => {
                self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Blocking single-frame push on the RX (switch -> warden) ring using adaptive spin + `eventfd`
    /// wakeup up to `timeout`.
    ///
    /// Returns the RX ring byte cursor immediately BEFORE pushing this frame.
    pub fn send_blocking(
        &self,
        frame: &NicFrame,
        timeout: Option<Duration>,
    ) -> Result<u64, ShmNicError> {
        let mut state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let RxProducerState {
            producer,
            scratch,
            next_seq,
            ..
        } = &mut *state;

        let Some(producer) = producer.as_mut() else {
            self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Err(ShmNicError::Ring(RingError::Closed));
        };

        let before = producer.producer_idx();
        let seq = *next_seq;
        if let Err(err) = encode_shm_frame_into(frame, seq, scratch) {
            self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
        match producer.push_blocking(scratch, timeout) {
            Ok(()) => {
                *next_seq = seq.wrapping_add(1);
                self.rx_enqueued_frames.fetch_add(1, Ordering::Relaxed);
                Ok(before)
            }
            Err(err) => {
                self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Non-blocking single-frame pop from the TX (warden -> switch) ring.
    pub fn try_recv(&self) -> Result<NicFrame, ShmNicError> {
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState {
            consumer, scratch, ..
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        match consumer.try_pop(scratch) {
            Ok(_) => match decode_shm_frame(scratch) {
                Ok(frame) => {
                    self.tx_dequeued_frames.fetch_add(1, Ordering::Relaxed);
                    Ok(frame)
                }
                Err(err) => {
                    self.malformed_tx_frames.fetch_add(1, Ordering::Relaxed);
                    Err(err)
                }
            },
            Err(err) => {
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Blocking single-frame pop from the TX (warden -> switch) ring using adaptive spin +
    /// `eventfd` wakeup up to `timeout`.
    pub fn recv_blocking(&self, timeout: Option<Duration>) -> Result<NicFrame, ShmNicError> {
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState {
            consumer, scratch, ..
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        match consumer.pop_blocking(scratch, timeout) {
            Ok(_) => match decode_shm_frame(scratch) {
                Ok(frame) => {
                    self.tx_dequeued_frames.fetch_add(1, Ordering::Relaxed);
                    Ok(frame)
                }
                Err(err) => {
                    self.malformed_tx_frames.fetch_add(1, Ordering::Relaxed);
                    Err(err)
                }
            },
            Err(err) => {
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Zero-allocation non-blocking pop from the TX (warden -> switch) ring copying packet payload
    /// bytes into caller-provided `payload_out` and returning the decoded [`VirtNicFrameHeader`].
    pub fn try_recv_into(
        &self,
        payload_out: &mut Vec<u8>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState {
            consumer, scratch, ..
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        match consumer.try_pop(scratch) {
            Ok(_) => match decode_shm_frame_ref(scratch) {
                Ok((header, payload)) => {
                    payload_out.clear();
                    payload_out.extend_from_slice(payload);
                    self.tx_dequeued_frames.fetch_add(1, Ordering::Relaxed);
                    Ok(header)
                }
                Err(err) => {
                    self.malformed_tx_frames.fetch_add(1, Ordering::Relaxed);
                    Err(err)
                }
            },
            Err(err) => {
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Zero-allocation blocking pop from the TX (warden -> switch) ring using adaptive spin +
    /// `eventfd` wakeup up to `timeout`, copying payload bytes into `payload_out`.
    pub fn recv_blocking_into(
        &self,
        payload_out: &mut Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState {
            consumer, scratch, ..
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        match consumer.pop_blocking(scratch, timeout) {
            Ok(_) => match decode_shm_frame_ref(scratch) {
                Ok((header, payload)) => {
                    payload_out.clear();
                    payload_out.extend_from_slice(payload);
                    self.tx_dequeued_frames.fetch_add(1, Ordering::Relaxed);
                    Ok(header)
                }
                Err(err) => {
                    self.malformed_tx_frames.fetch_add(1, Ordering::Relaxed);
                    Err(err)
                }
            },
            Err(err) => {
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Drain all unconsumed RX frames starting from the frozen warden's exact byte cursor
    /// `consumer_idx` (`WardenShmNicHandle::rx_consumer_idx()`), returning them in exact order and
    /// advancing the switch's drain watermark so repeated calls never double-deliver.
    ///
    /// Returns an error if `consumer_idx` is unaligned, exceeds `rx_producer_idx()`, is behind the
    /// last observed consumer tail, or if any frame fails integrity validation.
    pub fn drain_rx_from_checked(&self, consumer_idx: u64) -> Result<Vec<NicFrame>, ShmNicError> {
        let mut state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(producer) = state.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        let prod = producer.producer_idx();

        if !consumer_idx.is_multiple_of(FRAME_ALIGN as u64) {
            self.ring_errors.fetch_add(1, Ordering::Relaxed);
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "consumer_idx is not frame-aligned",
            )));
        }
        if consumer_idx > prod {
            self.ring_errors.fetch_add(1, Ordering::Relaxed);
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "consumer_idx exceeds producer_idx",
            )));
        }

        let effective_start = consumer_idx.max(state.drained_up_to);
        let raw_frames = match producer.drain_unconsumed_from(effective_start) {
            Ok(frames) => frames,
            Err(err) => {
                self.ring_errors.fetch_add(1, Ordering::Relaxed);
                return Err(ShmNicError::Ring(err));
            }
        };

        let mut decoded = Vec::with_capacity(raw_frames.len());
        for raw in raw_frames {
            decoded.push(decode_shm_frame(&raw)?);
        }

        state.drained_up_to = prod;
        self.published_rx_consumer_idx
            .fetch_max(prod, Ordering::AcqRel);
        Ok(decoded)
    }

    /// Read-only inspection of unconsumed RX frames in `[consumer_idx, rx_producer_idx())` via
    /// [`RingProducer::drain_unconsumed_from`] without advancing the switch's drain watermark.
    pub fn peek_unconsumed_rx_from(&self, consumer_idx: u64) -> Result<Vec<NicFrame>, ShmNicError> {
        let state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(producer) = state.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        let raw_frames = producer.drain_unconsumed_from(consumer_idx)?;
        let mut decoded = Vec::with_capacity(raw_frames.len());
        for raw in raw_frames {
            decoded.push(decode_shm_frame(&raw)?);
        }
        Ok(decoded)
    }

    /// Close both underlying shared-memory rings, waking any peer blocked on either direction.
    pub fn close(&self) {
        {
            let rx = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(producer) = rx.producer.as_ref() {
                producer.close();
            }
        }
        {
            let tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(consumer) = tx.consumer.as_ref() {
                consumer.close();
            }
        }
    }

    /// Returns `true` if either direction of the ring pair is closed or detached for handover.
    pub fn is_closed(&self) -> bool {
        let rx_closed = self
            .to_warden
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .producer
            .as_ref()
            .is_none_or(|p| p.is_closed());
        let tx_closed = self
            .from_warden
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .consumer
            .as_ref()
            .is_none_or(|c| c.is_closed());
        rx_closed || tx_closed
    }

    /// Snapshot of switch-side ring counters.
    pub fn stats(&self) -> SharedMemNicStats {
        SharedMemNicStats {
            rx_enqueued_frames: self.rx_enqueued_frames.load(Ordering::Relaxed),
            rx_dropped_frames: self.rx_dropped_frames.load(Ordering::Relaxed),
            tx_dequeued_frames: self.tx_dequeued_frames.load(Ordering::Relaxed),
            malformed_tx_frames: self.malformed_tx_frames.load(Ordering::Relaxed),
            ring_errors: self.ring_errors.load(Ordering::Relaxed),
        }
    }

    // ------------------------------------------------------------------------
    // Blue-Green Switch Self-Upgrade Standby Seam (M8)
    // ------------------------------------------------------------------------

    /// Clone all 7 switch-side descriptors (`to_warden` RX producer's 3 fds + `from_warden` TX
    /// consumer's 3 fds + companion `fd_sock`) and snapshot ring metadata WITHOUT modifying
    /// shared-memory `head`, `tail`, or peer state flags.
    pub fn try_clone_handover_fds(
        &self,
    ) -> Result<(SwitchShmHandoverFds, SwitchShmHandoverMeta), ShmNicError> {
        let rx = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(producer) = rx.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        let Some(consumer) = tx.consumer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        let (rx_shm_fd, rx_wake_rx_fd, rx_wake_tx_fd) = producer.try_clone_handover_fds()?;
        let (tx_shm_fd, tx_wake_rx_fd, tx_wake_tx_fd) = consumer.try_clone_handover_fds()?;
        let fd_sock = self.fd_sock.try_clone()?;

        let fds = SwitchShmHandoverFds {
            rx_shm_fd,
            rx_wake_rx_fd,
            rx_wake_tx_fd,
            tx_shm_fd,
            tx_wake_rx_fd,
            tx_wake_tx_fd,
            fd_sock,
        };
        let meta = SwitchShmHandoverMeta {
            rx_capacity: self.rx_capacity,
            rx_max_msg_len: self.rx_max_msg_len,
            tx_capacity: self.tx_capacity,
            tx_max_msg_len: self.tx_max_msg_len,
            next_seq: rx.next_seq,
            drained_up_to: rx.drained_up_to,
        };
        Ok((fds, meta))
    }

    /// Send a blue-green switch standby handover bundle (40-byte `"RVSW"` metadata + 7 fds)
    /// over Unix domain socket `sock` (`SCM_RIGHTS`) without disturbing the live ring pair.
    ///
    /// Pair on the standby switch process with [`Self::attach_standby_from_peer`].
    pub fn send_handover_to_standby(&self, sock: impl AsFd) -> Result<(), ShmNicError> {
        let (fds, meta) = self.try_clone_handover_fds()?;
        let payload = meta.encode();
        let borrowed = [
            fds.rx_shm_fd.as_fd(),
            fds.rx_wake_rx_fd.as_fd(),
            fds.rx_wake_tx_fd.as_fd(),
            fds.tx_shm_fd.as_fd(),
            fds.tx_wake_rx_fd.as_fd(),
            fds.tx_wake_tx_fd.as_fd(),
            fds.fd_sock.as_fd(),
        ];
        send_all_fds(sock, &payload, &borrowed)?;
        Ok(())
    }

    /// Attach a standby switch port to a live ring pair WITHOUT mutating `head`, `tail`, or peer
    /// state bits.
    ///
    /// Dropping the returned [`StandbySwitchShmNicPort`] before
    /// [`StandbySwitchShmNicPort::commit`] leaves the active switch's rings completely untouched.
    pub fn attach_standby(
        handover: SwitchShmHandoverFds,
        meta: SwitchShmHandoverMeta,
        spin_iters: u32,
    ) -> Result<StandbySwitchShmNicPort, ShmNicError> {
        let to_warden = RingProducer::attach_standby(
            handover.rx_shm_fd,
            handover.rx_wake_rx_fd,
            handover.rx_wake_tx_fd,
            SpinPolicy::Iters(spin_iters),
        )?;
        let from_warden = RingConsumer::attach_standby(
            handover.tx_shm_fd,
            handover.tx_wake_rx_fd,
            handover.tx_wake_tx_fd,
            SpinPolicy::Iters(spin_iters),
        )?;
        if to_warden.capacity() != meta.rx_capacity
            || to_warden.max_msg_len() != meta.rx_max_msg_len
        {
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "standby switch RX ring header does not match handover metadata",
            )));
        }
        if from_warden.capacity() != meta.tx_capacity
            || from_warden.max_msg_len() != meta.tx_max_msg_len
        {
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "standby switch TX ring header does not match handover metadata",
            )));
        }
        if (to_warden.max_msg_len() as usize) < VirtNicFrameHeader::WIRE_LEN
            || (from_warden.max_msg_len() as usize) < VirtNicFrameHeader::WIRE_LEN
        {
            return Err(ShmNicError::InvalidConfig(
                "standby switch NIC ring max_msg_len is smaller than VirtNicFrameHeader::WIRE_LEN",
            ));
        }
        Ok(StandbySwitchShmNicPort {
            to_warden,
            from_warden,
            fd_sock: handover.fd_sock,
            meta,
        })
    }

    /// Receive a blue-green switch standby handover bundle over Unix domain socket `sock`
    /// (`SCM_RIGHTS`) and attach in read-only standby mode without mutating `head`, `tail`, or
    /// peer state bits.
    pub fn attach_standby_from_peer(
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<StandbySwitchShmNicPort, ShmNicError> {
        let (payload, fds) = recv_all_fds(
            sock,
            SwitchShmHandoverMeta::WIRE_LEN,
            SHM_NIC_HANDOVER_FD_COUNT,
        )?;
        if fds.len() != SHM_NIC_HANDOVER_FD_COUNT {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "unexpected switch standby handover fd count",
            )));
        }
        let meta = SwitchShmHandoverMeta::decode(&payload)?;

        let mut iter = fds.into_iter();
        let handover = SwitchShmHandoverFds {
            rx_shm_fd: iter.next().unwrap(),
            rx_wake_rx_fd: iter.next().unwrap(),
            rx_wake_tx_fd: iter.next().unwrap(),
            tx_shm_fd: iter.next().unwrap(),
            tx_wake_rx_fd: iter.next().unwrap(),
            tx_wake_tx_fd: iter.next().unwrap(),
            fd_sock: iter.next().unwrap(),
        };
        Self::attach_standby(handover, meta, spin_iters)
    }

    /// Retire this active switch port during a planned blue-green switch self-upgrade WITHOUT
    /// setting `STATE_CLOSED` on either ring, returning the final `(next_seq, drained_up_to)`.
    ///
    /// Subsequent operations on this port cleanly report closed/disconnected without touching
    /// shared memory. Calling twice returns `Err(ShmNicError::Ring(RingError::Closed))`.
    pub fn detach_for_handover(&self) -> Result<(u64, u64), ShmNicError> {
        let mut rx = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let mut tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let producer = rx.producer.take();
        let consumer = tx.consumer.take();
        tx.dead = true;
        match (producer, consumer) {
            (Some(p), Some(c)) => {
                p.detach_for_handover();
                c.detach_for_handover();
                Ok((rx.next_seq, rx.drained_up_to))
            }
            (Some(p), None) => {
                p.detach_for_handover();
                Err(ShmNicError::Ring(RingError::Closed))
            }
            (None, Some(c)) => {
                c.detach_for_handover();
                Err(ShmNicError::Ring(RingError::Closed))
            }
            (None, None) => Err(ShmNicError::Ring(RingError::Closed)),
        }
    }
}

/// Cloned switch-side file descriptors for zero-downtime blue-green switch self-upgrade (M8).
///
/// Created by [`SharedMemNicPort::try_clone_handover_fds`] without mutating `head`, `tail`, or
/// peer state bits.
#[derive(Debug)]
pub struct SwitchShmHandoverFds {
    /// Shared-memory backing fd for the RX (switch -> warden) ring.
    pub rx_shm_fd: OwnedFd,
    /// Producer wakeup-receive fd for the RX (switch -> warden) ring.
    pub rx_wake_rx_fd: OwnedFd,
    /// Consumer wakeup-send fd for the RX (switch -> warden) ring.
    pub rx_wake_tx_fd: OwnedFd,
    /// Shared-memory backing fd for the TX (warden -> switch) ring.
    pub tx_shm_fd: OwnedFd,
    /// Consumer wakeup-receive fd for the TX (warden -> switch) ring.
    pub tx_wake_rx_fd: OwnedFd,
    /// Producer wakeup-send fd for the TX (warden -> switch) ring.
    pub tx_wake_tx_fd: OwnedFd,
    /// Cloned companion Unix domain socket connected to the warden.
    pub fd_sock: OwnedFd,
}

/// Wire-serialized 40-byte metadata accompanying [`SwitchShmHandoverFds`] (`"RVSW"` v1).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SwitchShmHandoverMeta {
    pub rx_capacity: u32,
    pub rx_max_msg_len: u32,
    pub tx_capacity: u32,
    pub tx_max_msg_len: u32,
    pub next_seq: u64,
    pub drained_up_to: u64,
}

impl SwitchShmHandoverMeta {
    /// Fixed wire length in bytes (`4 + 2 + 2 + 4*4 + 8*2 = 40`).
    pub const WIRE_LEN: usize = 40;

    /// Encode metadata into its fixed 40-byte little-endian `"RVSW"` wire payload.
    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&SWITCH_SHM_HANDOVER_MAGIC);
        out[4..6].copy_from_slice(&SWITCH_SHM_HANDOVER_VERSION.to_le_bytes());
        // 6..8 reserved = 0
        out[8..12].copy_from_slice(&self.rx_capacity.to_le_bytes());
        out[12..16].copy_from_slice(&self.rx_max_msg_len.to_le_bytes());
        out[16..20].copy_from_slice(&self.tx_capacity.to_le_bytes());
        out[20..24].copy_from_slice(&self.tx_max_msg_len.to_le_bytes());
        out[24..32].copy_from_slice(&self.next_seq.to_le_bytes());
        out[32..40].copy_from_slice(&self.drained_up_to.to_le_bytes());
        out
    }

    /// Decode and strictly validate a 40-byte `"RVSW"` handover metadata payload.
    pub fn decode(buf: &[u8]) -> Result<Self, ShmNicError> {
        if buf.len() != Self::WIRE_LEN {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "unexpected switch standby handover payload length",
            )));
        }
        if buf[0..4] != SWITCH_SHM_HANDOVER_MAGIC {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "invalid switch standby handover magic",
            )));
        }
        let version = u16::from_le_bytes([buf[4], buf[5]]);
        if version != SWITCH_SHM_HANDOVER_VERSION {
            return Err(ShmNicError::Ring(RingError::UnsupportedVersion {
                found: version,
                min: SWITCH_SHM_HANDOVER_VERSION,
                max: SWITCH_SHM_HANDOVER_VERSION,
            }));
        }
        let reserved = u16::from_le_bytes([buf[6], buf[7]]);
        if reserved != 0 {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "non-zero reserved switch standby handover flags",
            )));
        }
        Ok(Self {
            rx_capacity: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            rx_max_msg_len: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
            tx_capacity: u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]),
            tx_max_msg_len: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
            next_seq: u64::from_le_bytes(buf[24..32].try_into().unwrap()),
            drained_up_to: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
        })
    }
}

/// Read-only standby switch NIC port attached to a live shared-memory ring pair (M8).
///
/// Dropping before [`Self::commit`] performs ZERO writes to shared memory and does NOT set
/// `STATE_CLOSED`, leaving the active switch's rings completely untouched on upgrade rollback.
#[derive(Debug)]
pub struct StandbySwitchShmNicPort {
    to_warden: StandbyRingProducer,
    from_warden: StandbyRingConsumer,
    fd_sock: OwnedFd,
    meta: SwitchShmHandoverMeta,
}

impl StandbySwitchShmNicPort {
    /// Activate this standby switch port after the previous switch retired via
    /// [`SharedMemNicPort::detach_for_handover`], re-reading and validating live `head`/`tail`
    /// cursors from shared memory and continuing `next_seq` and `drained_up_to` monotonically.
    pub fn commit(
        self,
        committed_next_seq: Option<u64>,
        committed_drained_up_to: Option<u64>,
    ) -> Result<SharedMemNicPort, ShmNicError> {
        let to_warden = self.to_warden.commit()?;
        let from_warden = match self.from_warden.commit() {
            Ok(consumer) => consumer,
            Err(err) => {
                to_warden.detach_for_handover();
                return Err(err.into());
            }
        };
        let next_seq = committed_next_seq
            .unwrap_or(self.meta.next_seq)
            .max(self.meta.next_seq);
        let drained_up_to = committed_drained_up_to
            .unwrap_or(self.meta.drained_up_to)
            .max(self.meta.drained_up_to);
        Ok(SharedMemNicPort::from_parts(
            to_warden,
            from_warden,
            self.fd_sock,
            next_seq,
            drained_up_to,
        ))
    }

    /// Snapshot metadata captured during Phase 1 handover.
    pub const fn meta(&self) -> SwitchShmHandoverMeta {
        self.meta
    }

    /// RX (switch -> warden) ring capacity in bytes.
    pub const fn rx_capacity(&self) -> u32 {
        self.to_warden.capacity()
    }

    /// RX (switch -> warden) ring maximum wire message length in bytes.
    pub const fn rx_max_msg_len(&self) -> u32 {
        self.to_warden.max_msg_len()
    }

    /// TX (warden -> switch) ring capacity in bytes.
    pub const fn tx_capacity(&self) -> u32 {
        self.from_warden.capacity()
    }

    /// TX (warden -> switch) ring maximum wire message length in bytes.
    pub const fn tx_max_msg_len(&self) -> u32 {
        self.from_warden.max_msg_len()
    }

    /// Query kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the companion Unix
    /// domain socket.
    pub fn peer_cred(&self) -> Result<PeerCred, ShmNicError> {
        Ok(peer_cred(self.fd_sock.as_fd())?)
    }
}

impl NicPort for SharedMemNicPort {
    fn tx_dequeue_batch(&self, out: &mut Vec<NicFrame>, max: usize) -> usize {
        if max == 0 {
            return 0;
        }
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState {
            consumer,
            scratch,
            dead,
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            *dead = true;
            return 0;
        };

        let mut popped = 0usize;
        let mut malformed = 0u64;
        // Cap total pops to `max` so a hostile peer flooding malformed frames cannot spin forever.
        for _ in 0..max {
            match consumer.try_pop(scratch) {
                Ok(_) => match decode_shm_frame(scratch) {
                    Ok(frame) => {
                        out.push(frame);
                        popped += 1;
                    }
                    Err(_) => {
                        malformed += 1;
                    }
                },
                Err(RingError::Empty) => break,
                Err(RingError::Closed) => {
                    *dead = true;
                    break;
                }
                Err(_) => {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                    *dead = true;
                    break;
                }
            }
        }
        if popped > 0 {
            self.tx_dequeued_frames
                .fetch_add(popped as u64, Ordering::Relaxed);
        }
        if malformed > 0 {
            self.malformed_tx_frames
                .fetch_add(malformed, Ordering::Relaxed);
        }
        popped
    }

    fn rx_enqueue_batch(&self, frames: &[NicFrame]) -> usize {
        if frames.is_empty() {
            return 0;
        }
        let mut state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let RxProducerState {
            producer,
            scratch,
            next_seq,
            ..
        } = &mut *state;
        let Some(producer) = producer.as_mut() else {
            self.rx_dropped_frames
                .fetch_add(frames.len() as u64, Ordering::Relaxed);
            return 0;
        };

        let mut accepted = 0usize;
        for frame in frames {
            let seq = *next_seq;
            if encode_shm_frame_into(frame, seq, scratch).is_err() {
                break;
            }
            match producer.try_push(scratch) {
                Ok(()) => {
                    *next_seq = seq.wrapping_add(1);
                    accepted += 1;
                }
                Err(err) => {
                    if err.is_corrupted() {
                        self.ring_errors.fetch_add(1, Ordering::Relaxed);
                    }
                    break;
                }
            }
        }
        if accepted > 0 {
            self.rx_enqueued_frames
                .fetch_add(accepted as u64, Ordering::Relaxed);
        }
        let dropped = frames.len() - accepted;
        if dropped > 0 {
            self.rx_dropped_frames
                .fetch_add(dropped as u64, Ordering::Relaxed);
        }
        accepted
    }

    fn rx_enqueue(&self, frame: NicFrame) -> Result<u64, NicError> {
        self.try_send(&frame).map_err(map_shm_err_to_nic_err)
    }

    fn rx_consumer_idx(&self) -> u64 {
        self.published_rx_consumer_idx.load(Ordering::Acquire)
    }

    fn rx_producer_idx(&self) -> u64 {
        self.to_warden
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .producer
            .as_ref()
            .map_or(0, |p| p.producer_idx())
    }

    fn publish_rx_consumer_idx(&self, consumer_idx: u64) {
        let prod = self.rx_producer_idx();
        let clamped = consumer_idx.min(prod);
        self.published_rx_consumer_idx
            .fetch_max(clamped, Ordering::AcqRel);
    }

    fn drain_rx_from(&self, consumer_idx: u64) -> Vec<NicFrame> {
        self.drain_rx_from_checked(consumer_idx).unwrap_or_default()
    }

    fn tx_wake_fd(&self) -> Option<RawFd> {
        Some(self.tx_wake_raw_fd)
    }

    fn arm_tx_wakeup(&self) -> TxWake {
        let state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        if state.dead {
            return TxWake::Dead;
        }
        let Some(consumer) = state.consumer.as_ref() else {
            return TxWake::Dead;
        };
        match consumer.arm_wakeup() {
            Ok(true) => TxWake::Armed,
            Ok(false) => TxWake::Pending,
            Err(_) => TxWake::Dead,
        }
    }

    fn disarm_tx_wakeup(&self) {
        let state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(consumer) = state.consumer.as_ref() {
            let _ = consumer.disarm_wakeup();
        }
    }

    fn as_shm_nic(&self) -> Option<&SharedMemNicPort> {
        Some(self)
    }
}
