//! Pluggable volume RPC transport, blob I/O traits, and shared-memory ring transport.
//!
//! `RingVolumeTransport` frames versioned [`VolumeMessage`] packets directly over
//! [`rvisor_ring::RingEndpoint`] (100% safe, `#![forbid(unsafe_code)]`) with concurrent
//! multi-caller demultiplexing by `correlation_id` and out-of-band recall buffering.

use std::collections::{HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_protocol::BlobId;
use rvisor_ring::{RingConsumer, RingEndpoint, RingError, RingProducer};

use crate::error::VolumeClientError;
use crate::proto::{
    ExternalExtentRef, MIN_VOLUME_PROTO_VERSION, RecallNotice, VOLUME_PROTO_VERSION,
    VolumeFrameHeader, VolumeMessage, VolumeRequestEnvelope, VolumeResponse, WireVolumeError,
    is_supported_volume_version, negotiate_volume_version,
};

/// Pluggable extent-data uploader (typically backed by `rvisor-worker-pager`).
pub trait BlobUploader: Send + Sync {
    /// Upload dirty extent bytes to the content-addressed blob tier and return
    /// `(blob_id, offset, len)` locating the uploaded bytes within that blob.
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError>;

    /// Wait for previously uploaded blobs to reach the durable remote tier
    /// (invoked by `fsync` under [`crate::VolumeFsyncMode::RemoteDurable`]).
    fn sync_durable(&self) -> Result<(), VolumeClientError> {
        Ok(())
    }
}

impl<U: BlobUploader + ?Sized> BlobUploader for Arc<U> {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        (**self).upload_extent_data(bytes)
    }

    fn sync_durable(&self) -> Result<(), VolumeClientError> {
        (**self).sync_durable()
    }
}

/// Pluggable extent-data reader (typically backed by `rvisor-worker-pager`).
pub trait BlobReader: Send + Sync {
    /// Read `len` bytes starting at `offset` within content-addressed `blob`.
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError>;

    /// Read a pinned byte range from a lazily imported external bucket object.
    fn read_external_extent(&self, ext: &ExternalExtentRef) -> Result<Vec<u8>, VolumeClientError> {
        let _ = ext;
        Err(VolumeClientError::BlobIo(
            "external extent reads not supported by configured BlobReader".into(),
        ))
    }
}

impl<R: BlobReader + ?Sized> BlobReader for Arc<R> {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        (**self).read_extent(blob, offset, len)
    }

    fn read_external_extent(&self, ext: &ExternalExtentRef) -> Result<Vec<u8>, VolumeClientError> {
        (**self).read_external_extent(ext)
    }
}

/// Complete RVVM frame carried by one pager call. Matches
/// `rvisor_worker_pager::proto::MAX_VOLUME_RELAY_PAYLOAD`.
pub const MAX_RELAY_FRAME_LEN: usize = 120 * 1024;

/// Transport abstraction for sending versioned volume metadata RPCs and receiving
/// responses and pushed recall notifications.
pub trait VolumeTransport: Send + Sync {
    /// Maximum complete request frame, including the RVVM header.
    fn max_frame_len(&self) -> usize {
        VolumeFrameHeader::WIRE_LEN + crate::proto::MAX_VOLUME_FRAME_LEN as usize
    }

    /// Send a versioned RPC request envelope and await its response.
    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError>;

    /// Drain any unsolicited recall notices pushed by the service or relay.
    fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
        Ok(Vec::new())
    }

    /// Currently negotiated wire protocol version.
    fn protocol_version(&self) -> u16 {
        VOLUME_PROTO_VERSION
    }
}

impl<T: VolumeTransport + ?Sized> VolumeTransport for Arc<T> {
    fn max_frame_len(&self) -> usize {
        (**self).max_frame_len()
    }

    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        (**self).send_request(envelope)
    }

    fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
        (**self).drain_recalls()
    }

    fn protocol_version(&self) -> u16 {
        (**self).protocol_version()
    }
}

/// Incoming frame demultiplexer state for [`RingVolumeTransport`].
struct DemuxState {
    rx_busy: bool,
    responses: HashMap<u64, Result<VolumeResponse, VolumeClientError>>,
    hello_acks: HashMap<u64, u16>,
    recalls: VecDeque<RecallNotice>,
    closed_err: Option<VolumeClientError>,
    generation: u64,
}

impl DemuxState {
    fn new() -> Self {
        Self {
            rx_busy: false,
            responses: HashMap::new(),
            hello_acks: HashMap::new(),
            recalls: VecDeque::new(),
            closed_err: None,
            generation: 0,
        }
    }
}

/// RAII guard ensuring `rx_busy` is cleared and waiting callers are woken even on early exit.
struct RxBusyGuard<'a> {
    demux: &'a Mutex<DemuxState>,
    cv: &'a Condvar,
}

impl Drop for RxBusyGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
        st.rx_busy = false;
        self.cv.notify_all();
    }
}

struct RxHalf {
    consumer: RingConsumer,
    recv_buf: Vec<u8>,
}

/// Shared-memory ring transport wrapping [`RingEndpoint`] to talk to the worker volume relay.
///
/// Supports concurrent multi-threaded RPC callers via `correlation_id` demultiplexing,
/// out-of-band recall queueing, version negotiation (`Hello`/`HelloAck`), and endpoint
/// hot-swap on relay restart (`replace_endpoint`).
pub struct RingVolumeTransport {
    tx: Mutex<RingProducer>,
    rx: Mutex<RxHalf>,
    _fd_sock: Mutex<OwnedFd>,
    demux: Mutex<DemuxState>,
    cv: Condvar,
    next_corr_id: AtomicU64,
    proto_version: AtomicU16,
    timeout: Option<Duration>,
}

impl RingVolumeTransport {
    /// Wrap a connected [`RingEndpoint`] with a default 5-second RPC timeout.
    pub fn new(endpoint: RingEndpoint) -> Self {
        Self::with_timeout(endpoint, Some(Duration::from_secs(5)))
    }

    /// Wrap a connected [`RingEndpoint`] with an explicit blocking timeout (`None` = wait forever).
    pub fn with_timeout(endpoint: RingEndpoint, timeout: Option<Duration>) -> Self {
        let (tx, rx, fd_sock) = endpoint.split();
        Self {
            tx: Mutex::new(tx),
            rx: Mutex::new(RxHalf {
                consumer: rx,
                recv_buf: Vec::with_capacity(4096),
            }),
            _fd_sock: Mutex::new(fd_sock),
            demux: Mutex::new(DemuxState::new()),
            cv: Condvar::new(),
            next_corr_id: AtomicU64::new(1),
            proto_version: AtomicU16::new(VOLUME_PROTO_VERSION),
            timeout,
        }
    }

    /// Perform a version-negotiation `Hello` / `HelloAck` handshake with the volume relay.
    pub fn handshake(&self) -> Result<u16, VolumeClientError> {
        let corr_id = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let msg = VolumeMessage::Hello {
            min_version: MIN_VOLUME_PROTO_VERSION,
            max_version: VOLUME_PROTO_VERSION,
        };
        let frame = msg.encode_frame_version(VOLUME_PROTO_VERSION, corr_id)?;
        self.push_frame(&frame)?;

        let deadline = self.timeout.map(|d| Instant::now() + d);
        loop {
            let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ver) = st.hello_acks.remove(&corr_id) {
                if !is_supported_volume_version(ver) {
                    return Err(VolumeClientError::Wire(
                        rvisor_protocol::WireError::UnsupportedVersion(ver),
                    ));
                }
                self.proto_version.store(ver, Ordering::Release);
                return Ok(ver);
            }
            if let Some(err) = st.closed_err.clone() {
                return Err(err);
            }
            if !st.rx_busy {
                st.rx_busy = true;
                drop(st);
                let _guard = RxBusyGuard {
                    demux: &self.demux,
                    cv: &self.cv,
                };
                self.pump_one_frame(deadline)?;
                continue;
            }
            let remaining = remaining_until(deadline)?;
            match remaining {
                Some(dur) => {
                    let (new_st, res) = self
                        .cv
                        .wait_timeout(st, dur)
                        .unwrap_or_else(|e| e.into_inner());
                    if res.timed_out() && !new_st.hello_acks.contains_key(&corr_id) {
                        return Err(VolumeClientError::Timeout);
                    }
                }
                None => {
                    drop(self.cv.wait(st).unwrap_or_else(|e| e.into_inner()));
                }
            }
        }
    }

    /// Replace the underlying [`RingEndpoint`] after a relay restart or reconnect.
    ///
    /// Clears any latched disconnect error and stale response slots so subsequent RPCs run
    /// cleanly over the new ring pair.
    pub fn replace_endpoint(&self, endpoint: RingEndpoint) {
        let (new_tx, new_rx, new_fd_sock) = endpoint.split();
        {
            let mut tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            tx.close();
            *tx = new_tx;
        }
        {
            let mut rx = self.rx.lock().unwrap_or_else(|e| e.into_inner());
            rx.consumer.close();
            rx.consumer = new_rx;
            rx.recv_buf.clear();
        }
        {
            let mut fd = self._fd_sock.lock().unwrap_or_else(|e| e.into_inner());
            *fd = new_fd_sock;
        }
        let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
        st.closed_err = None;
        st.responses.clear();
        st.hello_acks.clear();
        st.generation = st.generation.wrapping_add(1);
        self.cv.notify_all();
    }

    /// Close both directions of the underlying ring, waking any blocked readers or writers.
    pub fn close(&self) {
        if let Ok(tx) = self.tx.lock() {
            tx.close();
        }
        if let Ok(rx) = self.rx.lock() {
            rx.consumer.close();
        }
        let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed_err.is_none() {
            st.closed_err = Some(VolumeClientError::Disconnected(
                "ring transport closed".into(),
            ));
        }
        self.cv.notify_all();
    }

    fn push_frame(&self, frame: &[u8]) -> Result<(), VolumeClientError> {
        let mut tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        tx.push_blocking(frame, self.timeout)
            .map_err(VolumeClientError::from)
    }

    /// Read and dispatch one incoming frame from the response ring.
    /// Caller MUST hold `rx_busy == true` (via `RxBusyGuard`).
    fn pump_one_frame(&self, deadline: Option<Instant>) -> Result<(), VolumeClientError> {
        let remaining = remaining_until(deadline)?;
        let decoded = {
            let mut rx = self.rx.lock().unwrap_or_else(|e| e.into_inner());
            let RxHalf { consumer, recv_buf } = &mut *rx;
            match consumer.pop_blocking(recv_buf, remaining) {
                Ok(_) => Ok(VolumeMessage::decode_frame(recv_buf)?),
                Err(e) => Err(e),
            }
        };
        match decoded {
            Ok((header, msg)) => {
                self.dispatch_incoming(header, msg);
                Ok(())
            }
            Err(RingError::Closed) => {
                let err = VolumeClientError::Disconnected("ring peer closed".into());
                let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
                st.closed_err = Some(err.clone());
                self.cv.notify_all();
                Err(err)
            }
            Err(RingError::TimedOut) => Err(VolumeClientError::Timeout),
            Err(other) => Err(VolumeClientError::from(other)),
        }
    }

    fn dispatch_incoming(&self, header: VolumeFrameHeader, msg: VolumeMessage) {
        let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
        match msg {
            VolumeMessage::Response(res) => {
                let mapped = res.map_err(VolumeClientError::from_wire_error);
                st.responses.insert(header.correlation_id, mapped);
                self.cv.notify_all();
            }
            VolumeMessage::HelloAck { negotiated_version } => {
                st.hello_acks
                    .insert(header.correlation_id, negotiated_version);
                self.cv.notify_all();
            }
            VolumeMessage::Recall(notice) => {
                st.recalls.push_back(notice);
            }
            VolumeMessage::Hello { .. } | VolumeMessage::Request(_) => {
                // Unexpected client-direction frame on response ring; ignore safely.
            }
        }
    }

    /// Non-blockingly pull any queued frames currently sitting in the receive ring.
    fn try_drain_ring(&self) -> Result<(), VolumeClientError> {
        let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
        if st.rx_busy {
            return Ok(());
        }
        st.rx_busy = true;
        drop(st);

        let _guard = RxBusyGuard {
            demux: &self.demux,
            cv: &self.cv,
        };
        loop {
            let decoded = {
                let mut rx = self.rx.lock().unwrap_or_else(|e| e.into_inner());
                let RxHalf { consumer, recv_buf } = &mut *rx;
                match consumer.try_pop(recv_buf) {
                    Ok(_) => Ok(VolumeMessage::decode_frame(recv_buf)?),
                    Err(e) => Err(e),
                }
            };
            match decoded {
                Ok((header, msg)) => {
                    self.dispatch_incoming(header, msg);
                }
                Err(RingError::Empty) => return Ok(()),
                Err(RingError::Closed) => {
                    let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
                    st.closed_err =
                        Some(VolumeClientError::Disconnected("ring peer closed".into()));
                    self.cv.notify_all();
                    return Ok(());
                }
                Err(other) => return Err(VolumeClientError::from(other)),
            }
        }
    }
}

impl VolumeTransport for RingVolumeTransport {
    fn max_frame_len(&self) -> usize {
        (self
            .tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .max_msg_len() as usize)
            .min(MAX_RELAY_FRAME_LEN)
    }

    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        let corr_id = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let version = self.proto_version.load(Ordering::Acquire);
        let frame = VolumeMessage::Request(envelope).encode_frame_version(version, corr_id)?;
        let start_gen = {
            let st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
            st.generation
        };
        self.push_frame(&frame)?;

        let deadline = self.timeout.map(|d| Instant::now() + d);
        loop {
            let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(res) = st.responses.remove(&corr_id) {
                return res;
            }
            if st.generation != start_gen {
                return Err(VolumeClientError::Disconnected(
                    "ring endpoint replaced while request was in flight".into(),
                ));
            }
            if let Some(err) = st.closed_err.clone() {
                return Err(err);
            }
            if !st.rx_busy {
                st.rx_busy = true;
                drop(st);
                let _guard = RxBusyGuard {
                    demux: &self.demux,
                    cv: &self.cv,
                };
                self.pump_one_frame(deadline)?;
                continue;
            }
            let remaining = remaining_until(deadline)?;
            match remaining {
                Some(dur) => {
                    let (new_st, res) = self
                        .cv
                        .wait_timeout(st, dur)
                        .unwrap_or_else(|e| e.into_inner());
                    if res.timed_out() && !new_st.responses.contains_key(&corr_id) {
                        return Err(VolumeClientError::Timeout);
                    }
                }
                None => {
                    drop(self.cv.wait(st).unwrap_or_else(|e| e.into_inner()));
                }
            }
        }
    }

    fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
        self.try_drain_ring()?;
        let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.recalls.drain(..).collect())
    }

    fn protocol_version(&self) -> u16 {
        self.proto_version.load(Ordering::Acquire)
    }
}

fn remaining_until(deadline: Option<Instant>) -> Result<Option<Duration>, VolumeClientError> {
    match deadline {
        None => Ok(None),
        Some(dl) => {
            let now = Instant::now();
            if now >= dl {
                Err(VolumeClientError::Timeout)
            } else {
                Ok(Some(dl - now))
            }
        }
    }
}

/// Relay/server peer helper wrapping the opposite [`RingEndpoint`] of a [`RingVolumeTransport`].
///
/// Used by worker-side volume relays (`rvisor-worker-pager`) and integration tests to decode
/// incoming `Hello` / `Request` frames, send `Response` frames, and push `Recall` notices.
pub struct RingVolumePeer {
    endpoint: RingEndpoint,
    negotiated_version: u16,
    recv_buf: Vec<u8>,
}

impl RingVolumePeer {
    /// Wrap the peer side of a [`rvisor_ring::RingPair`].
    pub fn new(endpoint: RingEndpoint) -> Self {
        Self {
            endpoint,
            negotiated_version: VOLUME_PROTO_VERSION,
            recv_buf: Vec::new(),
        }
    }

    /// Receive the next framed [`VolumeMessage`] from the client.
    /// Returns `Ok(None)` when the client closes the ring cleanly.
    pub fn recv_message(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<(VolumeFrameHeader, VolumeMessage)>, VolumeClientError> {
        match self.endpoint.recv_blocking(&mut self.recv_buf, timeout) {
            Ok(_) => {
                let decoded = VolumeMessage::decode_frame(&self.recv_buf)?;
                Ok(Some(decoded))
            }
            Err(RingError::Closed) => Ok(None),
            Err(RingError::TimedOut) => Err(VolumeClientError::Timeout),
            Err(other) => Err(VolumeClientError::from(other)),
        }
    }

    /// Send an RPC response frame correlated to `correlation_id`.
    pub fn send_response(
        &mut self,
        correlation_id: u64,
        resp: Result<VolumeResponse, WireVolumeError>,
        timeout: Option<Duration>,
    ) -> Result<(), VolumeClientError> {
        let frame = VolumeMessage::Response(resp)
            .encode_frame_version(self.negotiated_version, correlation_id)?;
        self.endpoint
            .send_blocking(&frame, timeout)
            .map_err(VolumeClientError::from)
    }

    /// Push an unsolicited lease recall notice onto the client's receive ring.
    pub fn push_recall(
        &mut self,
        notice: RecallNotice,
        timeout: Option<Duration>,
    ) -> Result<(), VolumeClientError> {
        let frame =
            VolumeMessage::Recall(notice).encode_frame_version(self.negotiated_version, 0)?;
        self.endpoint
            .send_blocking(&frame, timeout)
            .map_err(VolumeClientError::from)
    }

    /// Receive and service one incoming client frame, automatically answering `Hello`
    /// version negotiation and dispatching `Request` envelopes to `handler`.
    ///
    /// Returns `Ok(false)` when the client ring has been closed cleanly.
    pub fn serve_one<F>(
        &mut self,
        timeout: Option<Duration>,
        mut handler: F,
    ) -> Result<bool, VolumeClientError>
    where
        F: FnMut(VolumeRequestEnvelope) -> Result<VolumeResponse, VolumeClientError>,
    {
        let Some((header, msg)) = self.recv_message(timeout)? else {
            return Ok(false);
        };
        match msg {
            VolumeMessage::Hello {
                min_version,
                max_version,
            } => {
                let negotiated = negotiate_volume_version(min_version, max_version).ok_or(
                    VolumeClientError::Wire(rvisor_protocol::WireError::UnsupportedVersion(
                        max_version,
                    )),
                )?;
                self.negotiated_version = negotiated;
                let ack = VolumeMessage::HelloAck {
                    negotiated_version: negotiated,
                }
                .encode_frame_version(negotiated, header.correlation_id)?;
                self.endpoint
                    .send_blocking(&ack, timeout)
                    .map_err(VolumeClientError::from)?;
                Ok(true)
            }
            VolumeMessage::Request(env) => {
                let wire_res = handler(env).map_err(|e| e.to_wire_error());
                self.send_response(header.correlation_id, wire_res, timeout)?;
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    /// Close the peer endpoint.
    pub fn close(&self) {
        self.endpoint.close();
    }
}

/// [`VolumeTransport`] adapter that frames `RVVM` requests/responses over a worker-authenticated
/// relay callback (such as `rvisor_worker_pager::PagerClient::volume_relay_call`).
///
/// This keeps `rvisor-warden-volume` free of any direct dependency on `rvisor-worker-pager` while
/// allowing sandboxes to tunnel volume RPCs through their existing pager shared-memory ring
/// even under deny-all guest network egress policies.
///
/// Because pager volume relay calls are synchronous request/reply RPCs, [`VolumeTransport::drain_recalls`]
/// is a no-op on this transport; callers should poll recalls via
/// [`crate::SharedVolumeMount::poll_and_handle_recalls`] (`PollRecalls`).
pub struct RelayVolumeTransport<F> {
    volume_id: u64,
    forward: F,
    next_corr_id: AtomicU64,
    proto_version: AtomicU16,
}

impl<F> std::fmt::Debug for RelayVolumeTransport<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayVolumeTransport")
            .field("volume_id", &self.volume_id)
            .field("proto_version", &self.proto_version.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl<F> RelayVolumeTransport<F>
where
    F: Fn(u64, u64, &[u8]) -> Result<Vec<u8>, VolumeClientError> + Send + Sync,
{
    /// Create a relay-backed [`VolumeTransport`] bound to `volume_id`.
    ///
    /// `forward(volume_id, seq, frame_bytes)` sends an encoded `RVVM` request frame through the
    /// worker pager relay and returns the raw `RVVM` response frame from `rvisor-infra-volume`.
    pub fn new(volume_id: u64, forward: F) -> Self {
        Self {
            volume_id,
            forward,
            next_corr_id: AtomicU64::new(1),
            proto_version: AtomicU16::new(VOLUME_PROTO_VERSION),
        }
    }

    /// Perform a `Hello` / `HelloAck` version handshake through the relay.
    pub fn handshake(&self) -> Result<u16, VolumeClientError> {
        let corr_id = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let frame = VolumeMessage::Hello {
            min_version: MIN_VOLUME_PROTO_VERSION,
            max_version: VOLUME_PROTO_VERSION,
        }
        .encode_frame_version(VOLUME_PROTO_VERSION, corr_id)?;
        let reply_bytes = (self.forward)(self.volume_id, 0, &frame)?;
        let (hdr, msg) = VolumeMessage::decode_frame(&reply_bytes)?;
        if hdr.correlation_id != corr_id {
            return Err(VolumeClientError::UnexpectedResponse(
                "HelloAck correlation_id mismatch",
            ));
        }
        match msg {
            VolumeMessage::HelloAck { negotiated_version } => {
                if !is_supported_volume_version(negotiated_version) {
                    return Err(VolumeClientError::Wire(
                        rvisor_protocol::WireError::UnsupportedVersion(negotiated_version),
                    ));
                }
                self.proto_version
                    .store(negotiated_version, Ordering::Release);
                Ok(negotiated_version)
            }
            VolumeMessage::Response(Err(err)) => Err(VolumeClientError::from_wire_error(err)),
            _ => Err(VolumeClientError::UnexpectedResponse("HelloAck")),
        }
    }
}

impl<F> VolumeTransport for RelayVolumeTransport<F>
where
    F: Fn(u64, u64, &[u8]) -> Result<Vec<u8>, VolumeClientError> + Send + Sync,
{
    fn max_frame_len(&self) -> usize {
        MAX_RELAY_FRAME_LEN
    }

    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        let corr_id = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let seq = envelope.seq;
        let ver = self.proto_version.load(Ordering::Acquire);
        let frame = VolumeMessage::Request(envelope).encode_frame_version(ver, corr_id)?;
        let reply_bytes = (self.forward)(self.volume_id, seq, &frame)?;
        let (hdr, msg) = VolumeMessage::decode_frame(&reply_bytes)?;
        if hdr.correlation_id != corr_id {
            return Err(VolumeClientError::UnexpectedResponse(
                "Response correlation_id mismatch",
            ));
        }
        match msg {
            VolumeMessage::Response(Ok(resp)) => Ok(resp),
            VolumeMessage::Response(Err(err)) => Err(VolumeClientError::from_wire_error(err)),
            _ => Err(VolumeClientError::UnexpectedResponse("Response")),
        }
    }

    fn protocol_version(&self) -> u16 {
        self.proto_version.load(Ordering::Acquire)
    }
}
