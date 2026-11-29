//! Bidirectional shared-memory ring pair (`RingPair` / `RingEndpoint`) and Unix-socket handshake.
//!
//! Combines:
//! - An outgoing shared-memory framed SPSC ring (`tx: RingProducer`),
//! - An incoming shared-memory framed SPSC ring (`rx: RingConsumer`), and
//! - A connected Unix domain socket (`fd_sock`) for `SCM_RIGHTS` file-descriptor passing and
//!   `SO_PEERCRED` peer authentication.
//!
//! Use [`RingPair::create`] for local/paired endpoints, or [`RingPair::send_to_peer`] +
//! [`RingPair::attach_from_peer`] to establish a bidirectional ring pair across processes over an
//! existing connected Unix domain socket in a single `SCM_RIGHTS` handshake.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::time::Duration;

use crate::error::RingError;
#[cfg(not(target_os = "linux"))]
use crate::fdpass::set_nosigpipe;
use crate::fdpass::{
    PeerCred, create_unix_socketpair, peer_cred, recv_all_fds, recv_fds, send_all_fds, send_fds,
};
use crate::ring::{
    MIN_RING_VERSION, RING_VERSION, RingConfig, RingConsumer, RingProducer, ShmRing,
    is_supported_ring_version,
};

/// Magic bytes framing the [`RingPair`] Unix-socket handshake (`"RVHS"`).
const HANDSHAKE_MAGIC: [u8; 4] = *b"RVHS";

/// Fixed byte length of the handshake payload.
const HANDSHAKE_LEN: usize = 24;

/// Exact number of file descriptors sent in a [`RingPair`] handshake (3 per unidirectional ring).
const HANDSHAKE_FD_COUNT: usize = 6;

/// Configuration for a bidirectional [`RingPair`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RingPairConfig {
    /// Forward (initiator -> peer / request) ring configuration.
    pub req: RingConfig,
    /// Reverse (peer -> initiator / response) ring configuration.
    pub resp: RingConfig,
}

impl RingPairConfig {
    /// Creates a symmetric [`RingPairConfig`] using `cfg` for both directions.
    pub const fn symmetric(cfg: RingConfig) -> Self {
        Self {
            req: cfg,
            resp: cfg,
        }
    }

    /// Creates and validates an asymmetric [`RingPairConfig`].
    pub fn new(req: RingConfig, resp: RingConfig) -> Result<Self, RingError> {
        let pair = Self { req, resp };
        pair.validate()?;
        Ok(pair)
    }

    /// Validates both directional ring configurations.
    pub fn validate(&self) -> Result<(), RingError> {
        self.req.validate()?;
        self.resp.validate()?;
        Ok(())
    }
}

/// One side of a bidirectional shared-memory IPC channel with an attached Unix socket for
/// `SCM_RIGHTS` fd passing and `SO_PEERCRED` peer authentication.
#[derive(Debug)]
pub struct RingEndpoint {
    tx: RingProducer,
    rx: RingConsumer,
    fd_sock: OwnedFd,
}

impl RingEndpoint {
    /// Attempts to send one message on the outgoing ring without blocking.
    pub fn try_send(&mut self, msg: &[u8]) -> Result<(), RingError> {
        self.tx.try_push(msg)
    }

    /// Sends one message on the outgoing ring, blocking up to `timeout` if full.
    ///
    /// Fails with [`RingError::Closed`] as soon as the companion socket hangs up, so a peer
    /// process that died without closing its rings never stalls the caller until `timeout`.
    pub fn send_blocking(
        &mut self,
        msg: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), RingError> {
        self.tx
            .push_blocking_or_hangup(msg, timeout, Some(self.fd_sock.as_fd()))
    }

    /// Attempts to receive one message from the incoming ring without blocking.
    pub fn try_recv(&mut self, out: &mut Vec<u8>) -> Result<usize, RingError> {
        self.rx.try_pop(out)
    }

    /// Receives one message from the incoming ring, blocking up to `timeout` if empty.
    ///
    /// Fails with [`RingError::Closed`] (after draining queued messages) as soon as the
    /// companion socket hangs up, so a peer process that died never stalls the caller.
    pub fn recv_blocking(
        &mut self,
        out: &mut Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<usize, RingError> {
        self.rx
            .pop_blocking_or_hangup(out, timeout, Some(self.fd_sock.as_fd()))
    }

    /// Sends payload and up to [`crate::MAX_FDS_PER_MSG`] file descriptors on the companion Unix
    /// socket.
    pub fn send_fds(&self, payload: &[u8], fds: &[BorrowedFd<'_>]) -> Result<usize, RingError> {
        send_fds(self.fd_sock.as_fd(), payload, fds)
    }

    /// Receives payload and up to `max_fds` file descriptors from the companion Unix socket.
    pub fn recv_fds(
        &self,
        payload_buf: &mut [u8],
        max_fds: usize,
    ) -> Result<(usize, Vec<OwnedFd>), RingError> {
        recv_fds(self.fd_sock.as_fd(), payload_buf, max_fds)
    }

    /// Sends an arbitrary payload and arbitrarily many file descriptors (auto-chunked) on the
    /// companion Unix socket.
    pub fn send_all_fds(&self, payload: &[u8], fds: &[BorrowedFd<'_>]) -> Result<(), RingError> {
        send_all_fds(self.fd_sock.as_fd(), payload, fds)
    }

    /// Receives a framed payload and all associated file descriptors from the companion Unix
    /// socket, enforcing `max_payload` and `max_fds` limits.
    pub fn recv_all_fds(
        &self,
        max_payload: usize,
        max_fds: usize,
    ) -> Result<(Vec<u8>, Vec<OwnedFd>), RingError> {
        recv_all_fds(self.fd_sock.as_fd(), max_payload, max_fds)
    }

    /// Queries kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the companion
    /// Unix socket.
    pub fn peer_cred(&self) -> Result<PeerCred, RingError> {
        peer_cred(self.fd_sock.as_fd())
    }

    /// Returns a shared reference to the outgoing [`RingProducer`].
    pub fn tx(&self) -> &RingProducer {
        &self.tx
    }

    /// Returns a mutable reference to the outgoing [`RingProducer`].
    pub fn tx_mut(&mut self) -> &mut RingProducer {
        &mut self.tx
    }

    /// Returns a shared reference to the incoming [`RingConsumer`].
    pub fn rx(&self) -> &RingConsumer {
        &self.rx
    }

    /// Returns a mutable reference to the incoming [`RingConsumer`].
    pub fn rx_mut(&mut self) -> &mut RingConsumer {
        &mut self.rx
    }

    /// Returns a borrowed view of the companion Unix domain socket.
    pub fn fd_sock(&self) -> BorrowedFd<'_> {
        self.fd_sock.as_fd()
    }

    /// Returns the raw file descriptor of the companion Unix domain socket.
    pub fn fd_sock_raw_fd(&self) -> RawFd {
        self.fd_sock.as_raw_fd()
    }

    /// Returns the pollable wakeup file descriptor for incoming messages (`rx`).
    pub fn rx_wake_raw_fd(&self) -> RawFd {
        self.rx.wake_raw_fd()
    }

    /// Returns the pollable wakeup file descriptor for outgoing backpressure (`tx`).
    pub fn tx_wake_raw_fd(&self) -> RawFd {
        self.tx.wake_raw_fd()
    }

    /// Closes both the outgoing and incoming rings, waking any peer blocked on either direction.
    pub fn close(&self) {
        self.tx.close();
        self.rx.close();
    }

    /// Splits this endpoint into its underlying `(RingProducer, RingConsumer, OwnedFd)` parts so
    /// callers can move `tx` into a [`crate::MultiProducer`] or drive `tx` and `rx` on separate
    /// threads.
    pub fn split(self) -> (RingProducer, RingConsumer, OwnedFd) {
        (self.tx, self.rx, self.fd_sock)
    }
}

/// Factory and Unix-socket handshake entry point for bidirectional shared-memory ring pairs.
pub struct RingPair;

impl RingPair {
    /// Creates a locally connected pair of [`RingEndpoint`]s `(initiator, peer)` sharing two
    /// directional rings (`req`: initiator -> peer, `resp`: peer -> initiator) and a connected
    /// Unix socket pair.
    pub fn create(cfg: RingPairConfig) -> Result<(RingEndpoint, RingEndpoint), RingError> {
        cfg.validate()?;
        let (req_tx, req_rx) = ShmRing::create_pair(cfg.req)?;
        let (resp_tx, resp_rx) = ShmRing::create_pair(cfg.resp)?;
        let (sock_a, sock_b) = create_unix_socketpair()?;

        let initiator = RingEndpoint {
            tx: req_tx,
            rx: resp_rx,
            fd_sock: sock_a,
        };
        let peer = RingEndpoint {
            tx: resp_tx,
            rx: req_rx,
            fd_sock: sock_b,
        };
        Ok((initiator, peer))
    }

    /// Creates both shared-memory rings and transfers the remote half's 6 file descriptors (2
    /// sealed ring memfds + 4 wakeup fds) to the peer connected on `sock` in a single `SCM_RIGHTS`
    /// handshake.
    ///
    /// The returned [`RingEndpoint`] retains a `FD_CLOEXEC` clone of `sock` as its companion
    /// fd-passing channel so [`RingEndpoint::peer_cred`] reports the true kernel-authenticated
    /// remote process credentials. Callers should not send unrelated traffic on `sock` after the
    /// handshake.
    pub fn send_to_peer(sock: impl AsFd, cfg: RingPairConfig) -> Result<RingEndpoint, RingError> {
        cfg.validate()?;
        let sock = sock.as_fd();

        let (local_tx, remote_rx) = ShmRing::create_for_remote_consumer(cfg.req)?;
        let (local_rx, remote_tx) = ShmRing::create_for_remote_producer(cfg.resp)?;

        let mut payload = [0u8; HANDSHAKE_LEN];
        payload[0..4].copy_from_slice(&HANDSHAKE_MAGIC);
        payload[4..6].copy_from_slice(&RING_VERSION.to_le_bytes());
        payload[6..8].copy_from_slice(&0u16.to_le_bytes());
        payload[8..12].copy_from_slice(&cfg.req.capacity.to_le_bytes());
        payload[12..16].copy_from_slice(&cfg.req.max_msg_len.to_le_bytes());
        payload[16..20].copy_from_slice(&cfg.resp.capacity.to_le_bytes());
        payload[20..24].copy_from_slice(&cfg.resp.max_msg_len.to_le_bytes());

        let fds = [
            remote_rx.shm_fd.as_fd(),
            remote_rx.wake_rx_fd.as_fd(),
            remote_rx.wake_tx_fd.as_fd(),
            remote_tx.shm_fd.as_fd(),
            remote_tx.wake_rx_fd.as_fd(),
            remote_tx.wake_tx_fd.as_fd(),
        ];

        send_all_fds(sock, &payload, &fds)?;

        let fd_sock = sock.try_clone_to_owned().map_err(RingError::Io)?;
        #[cfg(not(target_os = "linux"))]
        set_nosigpipe(fd_sock.as_fd())?;

        Ok(RingEndpoint {
            tx: local_tx,
            rx: local_rx,
            fd_sock,
        })
    }

    /// Receives a [`RingPair`] handshake initiated by [`Self::send_to_peer`] on `sock`, validates
    /// version compatibility, Linux memfd shrink seals, and shared-memory headers, and returns the
    /// attached [`RingEndpoint`].
    ///
    /// `spin_iters` configures the adaptive busy-spin count on both the attached producer and
    /// consumer rings.
    pub fn attach_from_peer(sock: impl AsFd, spin_iters: u32) -> Result<RingEndpoint, RingError> {
        let sock = sock.as_fd();
        let (payload, fds) = recv_all_fds(sock, HANDSHAKE_LEN, HANDSHAKE_FD_COUNT)?;

        if payload.len() != HANDSHAKE_LEN {
            return Err(RingError::Protocol("unexpected RingPair handshake length"));
        }
        if fds.len() != HANDSHAKE_FD_COUNT {
            return Err(RingError::Protocol(
                "unexpected file descriptor count in RingPair handshake",
            ));
        }
        if payload[0..4] != HANDSHAKE_MAGIC {
            return Err(RingError::Protocol("invalid RingPair handshake magic"));
        }

        let version = u16::from_le_bytes([payload[4], payload[5]]);
        if !is_supported_ring_version(version) {
            return Err(RingError::UnsupportedVersion {
                found: version,
                min: MIN_RING_VERSION,
                max: RING_VERSION,
            });
        }
        let flags = u16::from_le_bytes([payload[6], payload[7]]);
        if flags != 0 {
            return Err(RingError::Protocol(
                "unknown non-zero RingPair handshake flags",
            ));
        }

        let req_capacity = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
        let req_max_msg_len =
            u32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]);
        let resp_capacity =
            u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
        let resp_max_msg_len =
            u32::from_le_bytes([payload[20], payload[21], payload[22], payload[23]]);

        let mut iter = fds.into_iter();
        let req_shm = iter
            .next()
            .ok_or(RingError::Protocol("missing req shm fd"))?;
        let req_cons_wake_rx = iter
            .next()
            .ok_or(RingError::Protocol("missing req cons wake rx fd"))?;
        let req_prod_wake_tx = iter
            .next()
            .ok_or(RingError::Protocol("missing req prod wake tx fd"))?;
        let resp_shm = iter
            .next()
            .ok_or(RingError::Protocol("missing resp shm fd"))?;
        let resp_prod_wake_rx = iter
            .next()
            .ok_or(RingError::Protocol("missing resp prod wake rx fd"))?;
        let resp_cons_wake_tx = iter
            .next()
            .ok_or(RingError::Protocol("missing resp cons wake tx fd"))?;

        let rx = RingConsumer::attach(req_shm, req_cons_wake_rx, req_prod_wake_tx, spin_iters)?;
        let tx = RingProducer::attach(resp_shm, resp_prod_wake_rx, resp_cons_wake_tx, spin_iters)?;

        // Cross-check handshake parameters against validated shared-memory headers.
        if rx.capacity() != req_capacity || rx.max_msg_len() != req_max_msg_len {
            return Err(RingError::Corrupted(
                "request ring header does not match handshake metadata",
            ));
        }
        if tx.capacity() != resp_capacity || tx.max_msg_len() != resp_max_msg_len {
            return Err(RingError::Corrupted(
                "response ring header does not match handshake metadata",
            ));
        }

        let fd_sock = sock.try_clone_to_owned().map_err(RingError::Io)?;
        #[cfg(not(target_os = "linux"))]
        set_nosigpipe(fd_sock.as_fd())?;

        Ok(RingEndpoint { tx, rx, fd_sock })
    }
}
