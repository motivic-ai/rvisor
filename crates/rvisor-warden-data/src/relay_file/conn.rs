//! Per-open-FD connection state, reconnect logic, and guest `read`/`write` framing for
//! [`super::WorkerRelayDataFile`].

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::WaitQueue;
use rvisor_kernel_fs::PollEvents;
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, FRAME_HEADER_LEN, MAX_DATA_FRAME_LEN, STATUS_INVALID_FRAME,
    STATUS_RING_LAGGED, STATUS_UNAUTHORIZED,
};
use rvisor_ring::SpinPolicy;

use super::super::client::WardenDataClient;
use super::super::error::WardenDataError;
use super::super::guest_file::MAX_CONNS;
use super::super::proto::DEFAULT_WARDEN_SPIN_BUDGET;
use super::super::scope::is_guest_opcode;
use super::dispatch::dispatch_frame;
use super::registry::{RelayShared, TrackedObjectSpec};
use super::wire::{append_error_frame, append_rvdt_header, validate_guest_request_header};
use super::{
    DETACHED, MAX_RX_QUEUE_BYTES, RECONNECT_CONNECT_TIMEOUT, RECONNECT_RETRY_BUDGET,
    RECONNECT_RETRY_INTERVAL, STEADY_RPC_TIMEOUT,
};

#[derive(Copy, Clone, Debug)]
pub(super) struct ParsedHeader {
    pub(super) raw_hdr: [u8; FRAME_HEADER_LEN],
    pub(super) flags: u16,
    pub(super) opcode: u16,
    pub(super) stream_id: u64,
}

pub(super) enum TxPhase {
    Header {
        buf: [u8; FRAME_HEADER_LEN],
        len: usize,
    },
    Body {
        hdr: ParsedHeader,
        buf: Vec<u8>,
        target: usize,
    },
    Discard {
        remaining: usize,
        reply: Option<Vec<u8>>,
    },
    Poisoned,
}

pub(super) struct RelayConnState {
    pub(super) client: Option<WardenDataClient>,
    /// True while this open FD holds a reserved connection slot in `RelayShared::reserved_conns`
    /// (from `on_open` until `detach_for_clone_with_thread` or `remove`).
    pub(super) slot_reserved: bool,
    /// True after a dead `WardenDataClient` was torn down due to daemon disconnect/restart and
    /// this open FD should transparently reconnect on the next guest request.
    pub(super) needs_reconnect: bool,
    /// Per-connection mapping from guest-visible `object_id` -> current daemon `object_id`.
    pub(super) client_object_ids: HashMap<u64, u64>,
    pub(super) tx: TxPhase,
    pub(super) rx: Vec<u8>,
    pub(super) rx_start: usize,
    pub(super) write_backpressure: bool,
    pub(super) eof: bool,
    pub(super) rx_err: Option<Errno>,
    pub(super) detached: bool,
}

impl RelayConnState {
    pub(super) fn new(client: WardenDataClient) -> Self {
        Self {
            client: Some(client),
            slot_reserved: true,
            needs_reconnect: false,
            client_object_ids: HashMap::new(),
            tx: TxPhase::Header {
                buf: [0u8; FRAME_HEADER_LEN],
                len: 0,
            },
            rx: Vec::with_capacity(4096),
            rx_start: 0,
            write_backpressure: false,
            eof: false,
            rx_err: None,
            detached: false,
        }
    }

    /// Immediately close and drop a dead `WardenDataClient` (releasing its `RingPair` FDs and
    /// shared-memory mappings) and mark this connection as needing transparent reconnect.
    ///
    /// Note: `shared.reserved_conns` is intentionally NOT decremented here because the open guest
    /// FD retains its `MAX_CONNS` slot until it is detached or closed.
    pub(super) fn teardown_dead_client(&mut self, shared: &RelayShared) {
        if let Some(mut client) = self.client.take() {
            client.close();
            shared.active_conns.fetch_sub(1, Ordering::AcqRel);
        }
        self.client_object_ids.clear();
        if !self.detached {
            self.needs_reconnect = true;
        }
    }

    /// Ensure this connection holds a live `WardenDataClient`.
    ///
    /// If the current client's `RingPair` is already observed closed BEFORE sending a request, or
    /// if a previous request tore down a dead client (`needs_reconnect == true`), this drops the
    /// stale `RingPair`, reconnects to `shared.relay_sock` with a short bounded retry, and
    /// re-registers all tracked Ring/Queue objects on the new client while preserving guest-visible
    /// `object_id` values.
    pub(super) fn ensure_connected(&mut self, shared: &RelayShared) -> Result<(), WardenDataError> {
        if self.detached || !self.slot_reserved {
            return Err(WardenDataError::Closed);
        }
        if self
            .client
            .as_ref()
            .is_some_and(WardenDataClient::is_closed)
        {
            self.teardown_dead_client(shared);
        }
        if self.client.is_some() {
            return Ok(());
        }

        let deadline = Instant::now() + RECONNECT_RETRY_BUDGET;
        loop {
            let last_err = match WardenDataClient::connect_unix_with_spin_policy(
                &shared.relay_sock,
                shared.job_id,
                SpinPolicy::Duration(DEFAULT_WARDEN_SPIN_BUDGET),
                Some(RECONNECT_CONNECT_TIMEOUT),
            ) {
                Ok(mut client) => {
                    let tracked = shared.snapshot_objects();
                    let mut mapped = HashMap::with_capacity(tracked.len());
                    let mut rereg_err = None;
                    for (guest_id, spec) in tracked {
                        match spec.open(&mut client) {
                            Ok(daemon_id) => {
                                mapped.insert(guest_id, daemon_id);
                            }
                            Err(err) => {
                                rereg_err = Some(err);
                                break;
                            }
                        }
                    }

                    if let Some(err) = rereg_err {
                        client.close();
                        if !err.is_transport_error() || Instant::now() >= deadline {
                            return Err(err);
                        }
                        err
                    } else {
                        let mut admitted = false;
                        let mut cur = shared.active_conns.load(Ordering::Acquire);
                        while cur < MAX_CONNS {
                            match shared.active_conns.compare_exchange_weak(
                                cur,
                                cur + 1,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ) {
                                Ok(_) => {
                                    admitted = true;
                                    break;
                                }
                                Err(observed) => cur = observed,
                            }
                        }
                        if !admitted {
                            client.close();
                            return Err(WardenDataError::RemoteInternal(
                                "sandbox MAX_CONNS limit reached".into(),
                            ));
                        }
                        client.set_timeout(Some(STEADY_RPC_TIMEOUT));
                        self.client = Some(client);
                        self.client_object_ids = mapped;
                        self.needs_reconnect = false;
                        return Ok(());
                    }
                }
                Err(err) => {
                    if !err.is_transport_error() || Instant::now() >= deadline {
                        return Err(err);
                    }
                    err
                }
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(last_err);
            }
            thread::sleep(remaining.min(RECONNECT_RETRY_INTERVAL));
        }
    }

    /// Ensure connected and resolve `guest_object_id` to its current daemon `object_id`, lazily
    /// opening it on this connection's client if another FD on the same sandbox opened it first.
    pub(super) fn resolve_daemon_object_id(
        &mut self,
        shared: &RelayShared,
        guest_id: u64,
        spec: &TrackedObjectSpec,
    ) -> Result<u64, WardenDataError> {
        self.ensure_connected(shared)?;
        if let Some(&daemon_id) = self.client_object_ids.get(&guest_id) {
            return Ok(daemon_id);
        }
        let client = self.client.as_mut().ok_or(WardenDataError::Closed)?;
        let daemon_id = spec.open(client)?;
        self.client_object_ids.insert(guest_id, daemon_id);
        Ok(daemon_id)
    }

    #[inline]
    fn rx_pending(&self) -> usize {
        self.rx.len().saturating_sub(self.rx_start)
    }

    #[inline]
    fn readable(&self) -> bool {
        self.rx_start < self.rx.len() || self.eof || self.rx_err.is_some()
    }

    fn events(&self) -> PollEvents {
        if self.detached {
            return DETACHED;
        }
        let mut ev = PollEvents::EMPTY;
        if self.readable() {
            ev |= PollEvents::IN;
        }
        if matches!(self.tx, TxPhase::Poisoned) {
            ev |= PollEvents::ERR | PollEvents::HUP;
        } else if (self.client.is_some() || self.needs_reconnect)
            && self.rx_pending() < MAX_RX_QUEUE_BYTES
        {
            ev |= PollEvents::OUT;
        }
        ev
    }

    fn compact_rx_if_needed(&mut self) {
        if self.rx_start == self.rx.len() {
            self.rx.clear();
            self.rx_start = 0;
        } else if self.rx_start >= 64 * 1024 && self.rx_start * 2 >= self.rx.len() {
            self.rx.drain(..self.rx_start);
            self.rx_start = 0;
        }
    }

    pub(super) fn push_error_frame(&mut self, opcode: u16, stream_id: u64, status: u16, msg: &str) {
        append_error_frame(&mut self.rx, opcode, stream_id, status, msg);
    }

    pub(super) fn push_ring_lagged_frame(
        &mut self,
        opcode: u16,
        stream_id: u64,
        requested_seq: u64,
        earliest_seq: u64,
        tail_seq: u64,
    ) {
        let msg = format!(
            "ring lagged: requested_seq={requested_seq} < earliest_seq={earliest_seq} (tail_seq={tail_seq})"
        );
        let msg_bytes = msg.as_bytes();
        let body_len = 8 + 8 + 8 + 4 + msg_bytes.len();
        append_rvdt_header(
            &mut self.rx,
            opcode,
            STATUS_RING_LAGGED,
            stream_id,
            body_len as u32,
        );
        self.rx.extend_from_slice(&requested_seq.to_le_bytes());
        self.rx.extend_from_slice(&earliest_seq.to_le_bytes());
        self.rx.extend_from_slice(&tail_seq.to_le_bytes());
        self.rx
            .extend_from_slice(&(msg_bytes.len() as u32).to_le_bytes());
        self.rx.extend_from_slice(msg_bytes);
    }
}

pub(super) struct RelayConn {
    pub(super) queue: Handle<WaitQueue>,
    pub(super) state: Mutex<RelayConnState>,
}

impl RelayConn {
    pub(super) fn state(&self) -> MutexGuard<'_, RelayConnState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn read(
        &self,
        buf: &mut [u8],
        shared: &RelayShared,
        thread: &RegisteredThread,
    ) -> Result<usize, Errno> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut notify_out = false;
        let res = {
            let mut st = self.state();
            if st.rx_start < st.rx.len() {
                let avail = st.rx.len() - st.rx_start;
                let n = buf.len().min(avail);
                buf[..n].copy_from_slice(&st.rx[st.rx_start..st.rx_start + n]);
                st.rx_start += n;
                st.compact_rx_if_needed();
                if st.write_backpressure && st.rx_pending() < MAX_RX_QUEUE_BYTES {
                    st.write_backpressure = false;
                    notify_out = true;
                }
                Ok(n)
            } else if let Some(err) = st.rx_err.take() {
                st.eof = true;
                Err(err)
            } else if st.eof {
                Ok(0)
            } else {
                Err(Errno::EAGAIN)
            }
        };
        if notify_out {
            shared.notify(self, PollEvents::OUT, thread);
        }
        res
    }

    pub(super) fn write(
        &self,
        data: &[u8],
        shared: &RelayShared,
        thread: &RegisteredThread,
    ) -> Result<usize, Errno> {
        if data.is_empty() {
            return Ok(0);
        }
        let mut notify_events = PollEvents::EMPTY;
        let res = {
            let mut st = self.state();
            if st.detached || matches!(st.tx, TxPhase::Poisoned) || shared.is_guardian_frozen() {
                return Err(Errno::EPIPE);
            }
            let mut consumed = 0usize;
            while consumed < data.len() {
                if st.rx_pending() >= MAX_RX_QUEUE_BYTES {
                    st.write_backpressure = true;
                    return if consumed > 0 {
                        if notify_events != PollEvents::EMPTY {
                            drop(st);
                            shared.notify(self, notify_events, thread);
                        }
                        Ok(consumed)
                    } else {
                        Err(Errno::EAGAIN)
                    };
                }
                let slice = &data[consumed..];
                match &mut st.tx {
                    TxPhase::Poisoned => {
                        return if consumed > 0 {
                            if notify_events != PollEvents::EMPTY {
                                drop(st);
                                shared.notify(self, notify_events, thread);
                            }
                            Ok(consumed)
                        } else {
                            Err(Errno::EPIPE)
                        };
                    }
                    TxPhase::Header { buf, len } => {
                        let take = slice.len().min(FRAME_HEADER_LEN - *len);
                        buf[*len..*len + take].copy_from_slice(&slice[..take]);
                        *len += take;
                        consumed += take;
                        if *len < FRAME_HEADER_LEN {
                            continue;
                        }
                        let raw_hdr = *buf;
                        *len = 0;

                        let magic = [raw_hdr[0], raw_hdr[1], raw_hdr[2], raw_hdr[3]];
                        let version = u16::from_le_bytes([raw_hdr[4], raw_hdr[5]]);
                        let flags = u16::from_le_bytes([raw_hdr[6], raw_hdr[7]]);
                        let opcode = u16::from_le_bytes([raw_hdr[8], raw_hdr[9]]);
                        let status = u16::from_le_bytes([raw_hdr[10], raw_hdr[11]]);
                        let stream_id = u64::from_le_bytes([
                            raw_hdr[12],
                            raw_hdr[13],
                            raw_hdr[14],
                            raw_hdr[15],
                            raw_hdr[16],
                            raw_hdr[17],
                            raw_hdr[18],
                            raw_hdr[19],
                        ]);
                        let payload_len = u32::from_le_bytes([
                            raw_hdr[20],
                            raw_hdr[21],
                            raw_hdr[22],
                            raw_hdr[23],
                        ]);

                        // Check magic and payload_len BEFORE allocating any payload buffer.
                        if magic != DATA_FRAME_MAGIC {
                            st.push_error_frame(
                                opcode,
                                stream_id,
                                STATUS_INVALID_FRAME,
                                "invalid RVDT frame magic",
                            );
                            st.tx = TxPhase::Poisoned;
                            st.eof = true;
                            st.write_backpressure = false;
                            notify_events |= PollEvents::IN | PollEvents::ERR | PollEvents::HUP;
                            break;
                        }
                        if payload_len > MAX_DATA_FRAME_LEN {
                            st.push_error_frame(
                                opcode,
                                stream_id,
                                STATUS_INVALID_FRAME,
                                "RVDT payload length exceeds maximum 16 MiB",
                            );
                            st.tx = TxPhase::Poisoned;
                            st.eof = true;
                            st.write_backpressure = false;
                            notify_events |= PollEvents::IN | PollEvents::ERR | PollEvents::HUP;
                            break;
                        }
                        let payload_len = payload_len as usize;

                        // Semantic header validation: framing is still intact, so we can discard
                        // the body without allocating and reply with InvalidFrame.
                        let bad_header_msg = validate_guest_request_header(version, flags, status);
                        if let Some(msg) = bad_header_msg {
                            let mut reply = Vec::new();
                            append_error_frame(
                                &mut reply,
                                opcode,
                                stream_id,
                                STATUS_INVALID_FRAME,
                                &msg,
                            );
                            if payload_len == 0 {
                                st.rx.extend_from_slice(&reply);
                                notify_events |= PollEvents::IN;
                            } else {
                                st.tx = TxPhase::Discard {
                                    remaining: payload_len,
                                    reply: Some(reply),
                                };
                            }
                            continue;
                        }

                        // Reject admin/internal/unknown opcodes before allocating payload memory.
                        if !is_guest_opcode(opcode) {
                            let mut reply = Vec::new();
                            append_error_frame(
                                &mut reply,
                                opcode,
                                stream_id,
                                STATUS_UNAUTHORIZED,
                                "opcode is not permitted in sandbox scope",
                            );
                            if payload_len == 0 {
                                st.rx.extend_from_slice(&reply);
                                notify_events |= PollEvents::IN;
                            } else {
                                st.tx = TxPhase::Discard {
                                    remaining: payload_len,
                                    reply: Some(reply),
                                };
                            }
                            continue;
                        }

                        let hdr = ParsedHeader {
                            raw_hdr,
                            flags,
                            opcode,
                            stream_id,
                        };
                        if payload_len == 0 {
                            dispatch_frame(&mut st, shared, hdr, &[]);
                            notify_events |= PollEvents::IN;
                        } else {
                            st.tx = TxPhase::Body {
                                hdr,
                                buf: Vec::with_capacity(payload_len.min(64 * 1024)),
                                target: payload_len,
                            };
                        }
                    }
                    TxPhase::Body { hdr, buf, target } => {
                        let need = *target - buf.len();
                        let take = slice.len().min(need);
                        buf.extend_from_slice(&slice[..take]);
                        consumed += take;
                        if buf.len() == *target {
                            let hdr = *hdr;
                            let payload = std::mem::take(buf);
                            st.tx = TxPhase::Header {
                                buf: [0u8; FRAME_HEADER_LEN],
                                len: 0,
                            };
                            dispatch_frame(&mut st, shared, hdr, &payload);
                            notify_events |= PollEvents::IN;
                        }
                    }
                    TxPhase::Discard { remaining, reply } => {
                        let take = slice.len().min(*remaining);
                        *remaining -= take;
                        consumed += take;
                        if *remaining == 0 {
                            if let Some(reply_bytes) = reply.take() {
                                st.rx.extend_from_slice(&reply_bytes);
                                notify_events |= PollEvents::IN;
                            }
                            st.tx = TxPhase::Header {
                                buf: [0u8; FRAME_HEADER_LEN],
                                len: 0,
                            };
                        }
                    }
                }
            }
            Ok(consumed)
        };
        if notify_events != PollEvents::EMPTY {
            shared.notify(self, notify_events, thread);
        }
        res
    }

    pub(super) fn readiness(&self) -> PollEvents {
        self.state().events()
    }
}
