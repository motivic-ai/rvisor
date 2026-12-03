//! Warden-side shared-memory data client (`WardenDataClient`) talking to `WorkerDataDaemon`
//! over `rvisor_ring::RingPair`.
//!
//! Keeps reusable `tx_buf` and `rx_buf` scratch buffers across RPCs (avoiding per-frame heap
//! allocations on the shared-memory hot path, matching `rvisor-warden-volume`'s sub-microsecond
//! RTT optimization) and tracks open Ring cursors and in-flight Queue claims for clean
//! [`super::snapshot::DataSessionSnapshot`] capture, resume, and clone isolation.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use rvisor_protocol::JobId;
use rvisor_ring::{RingEndpoint, RingPair, SpinPolicy};

use super::error::WardenDataError;
use super::proto::{
    BatchSliceIter, DEFAULT_WARDEN_SPIN_BUDGET, MAX_BATCH_ITEMS, MIN_WORKER_DATA_PROTO_VERSION,
    MSG_KIND_RESPONSE, OP_ERROR, OP_HELLO_ACK, OP_PONG, OP_QUEUE_ACKED, OP_QUEUE_DELIVERIES,
    OP_QUEUE_NACKED, OP_QUEUE_OPENED, OP_QUEUE_PUT_ACK, OP_RING_APPENDED, OP_RING_FETCHED,
    OP_RING_LAGGED, OP_RING_OPENED, OP_RING_SEEKED, OP_UPSTREAM_RELAY_REPLY, QueueDelivery,
    RingEntry, SeekTarget, WORKER_DATA_PROTO_VERSION, WireReader, decode_error_body,
    decode_frame_header, decode_ring_lagged_body, duration_to_ms_ceil, encode_hello_into,
    encode_ping_into, encode_queue_ack_into, encode_queue_create_or_open_into,
    encode_queue_get_into, encode_queue_nack_into, encode_queue_put_batch_into,
    encode_ring_append_batch_into, encode_ring_create_or_open_into, encode_ring_fetch_into,
    encode_ring_seek_into, encode_upstream_relay_into, is_supported_proto_version,
};
use super::snapshot::{SnapshotQueueClaim, SnapshotRingCursor};

/// Default blocking timeout per RPC on [`WardenDataClient`].
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Metadata returned when creating or opening a Ring.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingHandleInfo {
    pub ring_id: u64,
    pub earliest_seq: u64,
    pub tail_seq: u64,
    pub capacity: u32,
}

/// Acknowledgement returned after appending 1..N items to a Ring.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingAppendAck {
    pub first_seq: u64,
    pub last_seq: u64,
    pub tail_seq: u64,
}

/// Metadata returned by a Ring fetch (`ring_fetch_slices`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingFetchMeta {
    pub start_seq: u64,
    pub next_seq: u64,
    pub tail_seq: u64,
    pub count: usize,
}

/// Owned batch returned by [`WardenDataClient::ring_fetch`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RingFetchBatch {
    pub start_seq: u64,
    pub next_seq: u64,
    pub tail_seq: u64,
    pub items: Vec<RingEntry>,
}

/// Result of seeking a Ring reader cursor.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingSeekAck {
    pub cursor: u64,
    pub earliest_seq: u64,
    pub tail_seq: u64,
}

/// Metadata returned when creating or opening a Queue.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QueueHandleInfo {
    pub queue_id: u64,
    pub depth: u32,
}

/// Acknowledgement returned after enqueueing 1..N items to a Queue.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QueuePutAck {
    pub first_seq: u64,
    pub count: u32,
    pub depth: u32,
}

/// Shared-memory IPC client connecting a warden sandbox to its local `WorkerDataDaemon`.
#[derive(Debug)]
pub struct WardenDataClient {
    job_id: JobId,
    endpoint: RingEndpoint,
    negotiated_version: u16,
    hello_done: bool,
    answer_pending: bool,
    worker_max_msg_len: u32,
    next_req_id: u64,
    timeout: Option<Duration>,
    /// Reusable TX frame buffer (never reallocated once warmed up).
    tx_buf: Vec<u8>,
    /// Reusable RX frame buffer (never reallocated once warmed up).
    rx_buf: Vec<u8>,
    /// Map of open `ring_id -> ring_name` for snapshot capture.
    ring_names: HashMap<u64, String>,
    /// Tracked `(ring_id, reader_id) -> cursor` for snapshot capture.
    ring_cursors: HashMap<(u64, u64), u64>,
    /// Map of open `queue_id -> queue_name` for snapshot capture.
    queue_names: HashMap<u64, String>,
    /// Active unacknowledged queue claims keyed by `(queue_id, delivery_id) -> (queue_name, seq)`
    /// so claims from distinct queues can never collide even against servers with per-queue IDs.
    in_flight_claims: HashMap<(u64, u64), (String, u64)>,
}

impl WardenDataClient {
    /// Connect to a `WorkerDataDaemon` listening on a Unix domain socket, attach the
    /// `rvisor_ring::RingPair` transferred over `SCM_RIGHTS`, and negotiate the `RVDR` version.
    pub fn connect_unix(
        socket_path: impl AsRef<Path>,
        job_id: JobId,
    ) -> Result<Self, WardenDataError> {
        Self::connect_unix_with_spin_policy(
            socket_path,
            job_id,
            SpinPolicy::Duration(DEFAULT_WARDEN_SPIN_BUDGET),
            Some(DEFAULT_RPC_TIMEOUT),
        )
    }

    /// Connect to `WorkerDataDaemon` over Unix socket with explicit adaptive spin iterations and
    /// RPC timeout.
    pub fn connect_unix_with_config(
        socket_path: impl AsRef<Path>,
        job_id: JobId,
        spin_iters: u32,
        timeout: Option<Duration>,
    ) -> Result<Self, WardenDataError> {
        Self::connect_unix_with_spin_policy(
            socket_path,
            job_id,
            SpinPolicy::Iters(spin_iters),
            timeout,
        )
    }

    /// Connect to `WorkerDataDaemon` over Unix socket with an explicit pre-sleep [`SpinPolicy`]
    /// and RPC timeout.
    pub fn connect_unix_with_spin_policy(
        socket_path: impl AsRef<Path>,
        job_id: JobId,
        spin_policy: SpinPolicy,
        timeout: Option<Duration>,
    ) -> Result<Self, WardenDataError> {
        let stream = UnixStream::connect(socket_path.as_ref())?;
        let sock_timeout = timeout.map(|d| d.max(Duration::from_micros(1)));
        stream.set_read_timeout(sock_timeout)?;
        stream.set_write_timeout(sock_timeout)?;
        let endpoint = RingPair::attach_from_peer(&stream, spin_policy)?;
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(None);
        drop(stream);
        Self::connect_endpoint_with_timeout(endpoint, job_id, timeout)
    }

    /// Wrap an already-established [`RingEndpoint`] (e.g. from [`RingPair::create`]) and run the
    /// `Hello` / `HelloAck` handshake.
    pub fn connect_endpoint(
        endpoint: RingEndpoint,
        job_id: JobId,
    ) -> Result<Self, WardenDataError> {
        Self::connect_endpoint_with_timeout(endpoint, job_id, Some(DEFAULT_RPC_TIMEOUT))
    }

    /// Wrap an already-established [`RingEndpoint`] with an explicit per-RPC timeout.
    pub fn connect_endpoint_with_timeout(
        endpoint: RingEndpoint,
        job_id: JobId,
        timeout: Option<Duration>,
    ) -> Result<Self, WardenDataError> {
        let prealloc = (endpoint.tx().max_msg_len() as usize).min(64 * 1024);
        let mut client = Self {
            job_id,
            endpoint,
            negotiated_version: WORKER_DATA_PROTO_VERSION,
            hello_done: false,
            answer_pending: false,
            worker_max_msg_len: 0,
            next_req_id: 1,
            timeout,
            tx_buf: Vec::with_capacity(prealloc),
            rx_buf: Vec::with_capacity(prealloc),
            ring_names: HashMap::new(),
            ring_cursors: HashMap::new(),
            queue_names: HashMap::new(),
            in_flight_claims: HashMap::new(),
        };
        client.perform_hello()?;
        Ok(client)
    }

    /// Override the per-RPC blocking timeout.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    /// Return the active pre-sleep [`SpinPolicy`] on this client's `(tx, rx)` ring halves.
    pub fn spin_policy(&self) -> (SpinPolicy, SpinPolicy) {
        (
            self.endpoint.tx().spin_policy(),
            self.endpoint.rx().spin_policy(),
        )
    }

    /// How many times this client slept in the kernel for a reply.
    pub fn rx_wake_count(&self) -> u64 {
        self.endpoint.rx().wake_count()
    }

    /// Override the pre-sleep [`SpinPolicy`] on both halves of this client's ring endpoint.
    pub fn set_spin_policy(&mut self, policy: SpinPolicy) {
        self.endpoint.tx_mut().set_spin_policy(policy);
        self.endpoint.rx_mut().set_spin_policy(policy);
    }

    /// Return this client's job identifier.
    pub const fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Return the negotiated `RVDR` wire protocol version.
    pub const fn negotiated_version(&self) -> u16 {
        self.negotiated_version
    }

    /// Return the daemon-advertised maximum response frame length in bytes.
    pub const fn worker_max_msg_len(&self) -> u32 {
        self.worker_max_msg_len
    }

    /// Send a lightweight `Ping` RPC over shared memory and await `Pong`.
    pub fn ping(&mut self) -> Result<(), WardenDataError> {
        let req_id = self.alloc_req_id();
        encode_ping_into(&mut self.tx_buf, self.negotiated_version, req_id)?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_PONG => {
                WireReader::new(&self.rx_buf[20..]).expect_eof()?;
                Ok(())
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to Ping"
            ))),
        }
    }

    /// Create or open a worker-local bounded Ring by name.
    pub fn ring_create_or_open(
        &mut self,
        name: &str,
        capacity: u32,
    ) -> Result<RingHandleInfo, WardenDataError> {
        let req_id = self.alloc_req_id();
        encode_ring_create_or_open_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            name,
            capacity,
        )?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_RING_OPENED => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let ring_id = r.get_u64()?;
                let earliest_seq = r.get_u64()?;
                let tail_seq = r.get_u64()?;
                let capacity = r.get_u32()?;
                r.expect_eof()?;
                self.ring_names.insert(ring_id, name.to_owned());
                Ok(RingHandleInfo {
                    ring_id,
                    earliest_seq,
                    tail_seq,
                    capacity,
                })
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to RingCreateOrOpen"
            ))),
        }
    }

    /// Append a single item to `ring_id`.
    pub fn ring_append(
        &mut self,
        ring_id: u64,
        payload: &[u8],
    ) -> Result<RingAppendAck, WardenDataError> {
        self.ring_append_batch(ring_id, &[payload])
    }

    /// Append a batch of items to `ring_id` in a single shared-memory ring transfer.
    pub fn ring_append_batch<B: AsRef<[u8]>>(
        &mut self,
        ring_id: u64,
        items: &[B],
    ) -> Result<RingAppendAck, WardenDataError> {
        let req_id = self.alloc_req_id();
        encode_ring_append_batch_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            ring_id,
            items,
        )?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_RING_APPENDED => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let first_seq = r.get_u64()?;
                let last_seq = r.get_u64()?;
                let tail_seq = r.get_u64()?;
                r.expect_eof()?;
                Ok(RingAppendAck {
                    first_seq,
                    last_seq,
                    tail_seq,
                })
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to RingAppendBatch"
            ))),
        }
    }

    /// Fetch pending entries from `reader_id`'s cursor up to `tail_seq`, advancing the cursor.
    ///
    /// Returns [`WardenDataError::RingLagged`] if `reader_id` has fallen behind `earliest_seq`.
    pub fn ring_fetch(
        &mut self,
        ring_id: u64,
        reader_id: u64,
        max_items: u32,
        max_bytes: u32,
    ) -> Result<RingFetchBatch, WardenDataError> {
        let mut items = Vec::new();
        let meta =
            self.ring_fetch_slices(ring_id, reader_id, max_items, max_bytes, |seq, payload| {
                items.push(RingEntry {
                    seq,
                    payload: payload.to_vec(),
                });
            })?;
        Ok(RingFetchBatch {
            start_seq: meta.start_seq,
            next_seq: meta.next_seq,
            tail_seq: meta.tail_seq,
            items,
        })
    }

    /// Zero-per-item-allocation Ring fetch: validates all slices and exact EOF up-front, then
    /// invokes `on_item(seq, payload_slice)` for each entry decoded directly out of the client's
    /// reusable `rx_buf`.
    pub fn ring_fetch_slices<F>(
        &mut self,
        ring_id: u64,
        reader_id: u64,
        max_items: u32,
        max_bytes: u32,
        on_item: F,
    ) -> Result<RingFetchMeta, WardenDataError>
    where
        F: FnMut(u64, &[u8]),
    {
        self.ring_fetch_from(ring_id, reader_id, u64::MAX, max_items, max_bytes, on_item)
    }

    pub(crate) fn ring_fetch_from<F>(
        &mut self,
        ring_id: u64,
        reader_id: u64,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        mut on_item: F,
    ) -> Result<RingFetchMeta, WardenDataError>
    where
        F: FnMut(u64, &[u8]),
    {
        let req_id = self.alloc_req_id();
        encode_ring_fetch_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            ring_id,
            reader_id,
            from_seq,
            max_items,
            max_bytes,
        )?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_RING_FETCHED => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let start_seq = r.get_u64()?;
                let next_seq = r.get_u64()?;
                let tail_seq = r.get_u64()?;
                let count = r.get_u32()? as usize;
                // Validate every slice length + exact EOF BEFORE invoking `on_item` or advancing
                // tracked cursor state!
                let iter = BatchSliceIter::parse_exact(r.rest(), count)?;
                for (idx, payload) in iter.enumerate() {
                    on_item(start_seq.saturating_add(idx as u64), payload);
                }
                self.ring_cursors.insert((ring_id, reader_id), next_seq);
                Ok(RingFetchMeta {
                    start_seq,
                    next_seq,
                    tail_seq,
                    count,
                })
            }
            OP_RING_LAGGED => Err(self.refusal(decode_ring_lagged_body(&self.rx_buf[20..]))),
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to RingFetch"
            ))),
        }
    }

    /// Move `reader_id`'s cursor on `ring_id` to `target`.
    pub fn ring_seek(
        &mut self,
        ring_id: u64,
        reader_id: u64,
        target: SeekTarget,
    ) -> Result<RingSeekAck, WardenDataError> {
        let req_id = self.alloc_req_id();
        encode_ring_seek_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            ring_id,
            reader_id,
            target,
        )?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_RING_SEEKED => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let cursor = r.get_u64()?;
                let earliest_seq = r.get_u64()?;
                let tail_seq = r.get_u64()?;
                r.expect_eof()?;
                self.ring_cursors.insert((ring_id, reader_id), cursor);
                Ok(RingSeekAck {
                    cursor,
                    earliest_seq,
                    tail_seq,
                })
            }
            OP_RING_LAGGED => Err(self.refusal(decode_ring_lagged_body(&self.rx_buf[20..]))),
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to RingSeek"
            ))),
        }
    }

    /// Create or open a worker-local competing multi-reader Queue by name.
    pub fn queue_create_or_open(
        &mut self,
        name: &str,
        capacity: u32,
        default_visibility_timeout: Duration,
    ) -> Result<QueueHandleInfo, WardenDataError> {
        let req_id = self.alloc_req_id();
        let vis_ms = duration_to_ms_ceil(default_visibility_timeout);
        encode_queue_create_or_open_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            name,
            capacity,
            vis_ms,
        )?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_QUEUE_OPENED => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let queue_id = r.get_u64()?;
                let depth = r.get_u32()?;
                r.expect_eof()?;
                self.queue_names.insert(queue_id, name.to_owned());
                Ok(QueueHandleInfo { queue_id, depth })
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to QueueCreateOrOpen"
            ))),
        }
    }

    /// Enqueue a single payload onto `queue_id`.
    pub fn queue_put(
        &mut self,
        queue_id: u64,
        payload: &[u8],
    ) -> Result<QueuePutAck, WardenDataError> {
        self.queue_put_batch(queue_id, &[payload])
    }

    /// Enqueue a batch of payloads onto `queue_id` in one shared-memory ring transfer.
    pub fn queue_put_batch<B: AsRef<[u8]>>(
        &mut self,
        queue_id: u64,
        items: &[B],
    ) -> Result<QueuePutAck, WardenDataError> {
        let req_id = self.alloc_req_id();
        encode_queue_put_batch_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            queue_id,
            items,
        )?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_QUEUE_PUT_ACK => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let first_seq = r.get_u64()?;
                let count = r.get_u32()?;
                let depth = r.get_u32()?;
                r.expect_eof()?;
                Ok(QueuePutAck {
                    first_seq,
                    count,
                    depth,
                })
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to QueuePutBatch"
            ))),
        }
    }

    /// Claim up to `max_items` deliveries from `queue_id` with an optional visibility timeout
    /// (`Duration::ZERO` uses the queue's default visibility timeout; non-zero sub-millisecond
    /// durations round up to `1 ms`).
    pub fn queue_get(
        &mut self,
        queue_id: u64,
        consumer_id: u64,
        max_items: u32,
        visibility_timeout: Duration,
    ) -> Result<Vec<QueueDelivery>, WardenDataError> {
        let req_id = self.alloc_req_id();
        let vis_ms = duration_to_ms_ceil(visibility_timeout);
        encode_queue_get_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            queue_id,
            consumer_id,
            max_items,
            vis_ms,
        )?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_QUEUE_DELIVERIES => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let count = r.get_u32()? as usize;
                if count > MAX_BATCH_ITEMS {
                    return Err(WardenDataError::Protocol(format!(
                        "QueueDeliveries count {count} exceeds maximum {MAX_BATCH_ITEMS}"
                    )));
                }
                let min_bytes = count.checked_mul(24).ok_or_else(|| {
                    WardenDataError::Protocol("QueueDeliveries byte length overflow".into())
                })?;
                if r.remaining() < min_bytes {
                    return Err(WardenDataError::Protocol(format!(
                        "truncated QueueDeliveries frame: count={count} requires at least {min_bytes} bytes, only {} remaining",
                        r.remaining()
                    )));
                }
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    let delivery_id = r.get_u64()?;
                    let seq = r.get_u64()?;
                    let attempts = r.get_u32()?;
                    let payload = r.get_bytes()?.to_vec();
                    items.push(QueueDelivery {
                        delivery_id,
                        seq,
                        attempts,
                        payload,
                    });
                }
                r.expect_eof()?;
                let qname = self
                    .queue_names
                    .get(&queue_id)
                    .cloned()
                    .unwrap_or_else(|| format!("queue:{queue_id}"));
                for item in &items {
                    self.in_flight_claims
                        .insert((queue_id, item.delivery_id), (qname.clone(), item.seq));
                }
                Ok(items)
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to QueueGet"
            ))),
        }
    }

    /// Acknowledge one or more claimed queue deliveries.
    pub fn queue_ack(
        &mut self,
        queue_id: u64,
        delivery_ids: &[u64],
    ) -> Result<u32, WardenDataError> {
        let req_id = self.alloc_req_id();
        encode_queue_ack_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            queue_id,
            delivery_ids,
        )?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_QUEUE_ACKED => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let count = r.get_u32()?;
                r.expect_eof()?;
                for &id in delivery_ids {
                    self.in_flight_claims.remove(&(queue_id, id));
                }
                Ok(count)
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to QueueAck"
            ))),
        }
    }

    /// Negative-acknowledge one or more claimed queue deliveries, returning them to ready.
    pub fn queue_nack(
        &mut self,
        queue_id: u64,
        delivery_ids: &[u64],
    ) -> Result<u32, WardenDataError> {
        let req_id = self.alloc_req_id();
        encode_queue_nack_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            queue_id,
            delivery_ids,
        )?;
        let (op, _ver) = self.exchange(req_id)?;
        match op {
            OP_QUEUE_NACKED => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let count = r.get_u32()?;
                r.expect_eof()?;
                for &id in delivery_ids {
                    self.in_flight_claims.remove(&(queue_id, id));
                }
                Ok(count)
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to QueueNack"
            ))),
        }
    }

    /// Forward a binary payload to the daemon's configured upstream relay hook for a remote object.
    ///
    /// Because the reply must traverse an upstream network round trip (`>= 100 µs`), this
    /// temporarily disables the RX pre-sleep spin (`SpinPolicy::Iters(0)`) while awaiting the
    /// reply and restores the client's previous RX spin policy on return.
    pub fn upstream_relay(
        &mut self,
        object_id: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, WardenDataError> {
        let req_id = self.alloc_req_id();
        encode_upstream_relay_into(
            &mut self.tx_buf,
            self.negotiated_version,
            req_id,
            object_id,
            payload,
        )?;
        let saved_rx_policy = self.endpoint.rx().spin_policy();
        self.endpoint.rx_mut().set_spin_policy(SpinPolicy::Iters(0));
        let exchange_res = self.exchange(req_id);
        self.endpoint.rx_mut().set_spin_policy(saved_rx_policy);
        let (op, _ver) = exchange_res?;
        match op {
            OP_UPSTREAM_RELAY_REPLY => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let bytes = r.get_bytes()?.to_vec();
                r.expect_eof()?;
                Ok(bytes)
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to UpstreamRelay"
            ))),
        }
    }

    /// Snapshot all currently tracked open Ring reader cursors in deterministic order.
    pub fn ring_cursors_snapshot(&self) -> Vec<SnapshotRingCursor> {
        let mut out: Vec<SnapshotRingCursor> = self
            .ring_cursors
            .iter()
            .filter_map(|(&(ring_id, reader_id), &cursor)| {
                let ring_name = self.ring_names.get(&ring_id)?.clone();
                Some(SnapshotRingCursor {
                    ring_name,
                    reader_id,
                    cursor,
                })
            })
            .collect();
        out.sort_by(|a, b| {
            a.ring_name
                .cmp(&b.ring_name)
                .then(a.reader_id.cmp(&b.reader_id))
        });
        out
    }

    /// Snapshot all currently tracked unacknowledged Queue claims in deterministic order.
    pub fn in_flight_claims_snapshot(&self) -> Vec<SnapshotQueueClaim> {
        let mut out: Vec<SnapshotQueueClaim> = self
            .in_flight_claims
            .iter()
            .map(
                |(&(_queue_id, delivery_id), (queue_name, seq))| SnapshotQueueClaim {
                    queue_name: queue_name.clone(),
                    delivery_id,
                    seq: *seq,
                },
            )
            .collect();
        out.sort_by(|a, b| {
            a.queue_name
                .cmp(&b.queue_name)
                .then(a.delivery_id.cmp(&b.delivery_id))
                .then(a.seq.cmp(&b.seq))
        });
        out
    }

    /// Clear locally tracked in-flight queue claims (used on clone restore).
    pub fn clear_in_flight_claims(&mut self) {
        self.in_flight_claims.clear();
    }

    /// Re-open each ring from `cursors` and seek its reader to the exact saved sequence number.
    pub fn restore_ring_cursors(
        &mut self,
        cursors: &[SnapshotRingCursor],
    ) -> Result<Vec<(String, RingHandleInfo)>, WardenDataError> {
        let mut opened = Vec::with_capacity(cursors.len());
        for c in cursors {
            let info = self.ring_create_or_open(&c.ring_name, 0)?;
            let _ = self.ring_seek(info.ring_id, c.reader_id, SeekTarget::Exact(c.cursor))?;
            opened.push((c.ring_name.clone(), info));
        }
        Ok(opened)
    }

    /// Close the underlying shared-memory ring pair.
    pub fn close(&mut self) {
        self.endpoint.close();
    }

    /// Returns `true` if either direction of the underlying shared-memory ring pair is closed.
    pub fn is_closed(&self) -> bool {
        self.endpoint.tx().is_closed() || self.endpoint.rx().is_closed()
    }

    fn perform_hello(&mut self) -> Result<(), WardenDataError> {
        let req_id = self.alloc_req_id();
        encode_hello_into(
            &mut self.tx_buf,
            req_id,
            MIN_WORKER_DATA_PROTO_VERSION,
            WORKER_DATA_PROTO_VERSION,
            self.job_id,
        )?;
        let (op, header_version) = self.exchange(req_id)?;
        match op {
            OP_HELLO_ACK => {
                let mut r = WireReader::new(&self.rx_buf[20..]);
                let negotiated = r.get_u16()?;
                let worker_max_msg_len = r.get_u32()?;
                r.expect_eof()?;
                if !is_supported_proto_version(negotiated) {
                    return Err(WardenDataError::UnsupportedVersion {
                        found: negotiated,
                        min: MIN_WORKER_DATA_PROTO_VERSION,
                        max: WORKER_DATA_PROTO_VERSION,
                    });
                }
                if header_version != negotiated {
                    return Err(WardenDataError::UnsupportedVersion {
                        found: header_version,
                        min: negotiated,
                        max: negotiated,
                    });
                }
                self.negotiated_version = negotiated;
                self.worker_max_msg_len = worker_max_msg_len;
                self.hello_done = true;
                Ok(())
            }
            OP_ERROR => Err(self.refusal(decode_error_body(&self.rx_buf[20..]))),
            other => Err(WardenDataError::Protocol(format!(
                "unexpected response opcode 0x{other:02x} to Hello"
            ))),
        }
    }

    /// After a call returned an error: whether its request reached the ring and the daemon's
    /// answer to it was not read. The daemon may then have carried the request out.
    pub fn answer_lost(&self) -> bool {
        self.answer_pending
    }

    /// The daemon answered that it refused or failed the request.
    fn refusal(&mut self, decoded: Result<WardenDataError, WardenDataError>) -> WardenDataError {
        self.answer_pending = decoded.is_err();
        decoded.unwrap_or_else(|undecodable| undecodable)
    }

    #[inline]
    fn alloc_req_id(&mut self) -> u64 {
        self.answer_pending = false;
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    /// Send `self.tx_buf` and receive the matching response directly into `self.rx_buf` with zero
    /// buffer reallocations, validating header framing, wire version, and `req_id`.
    #[inline]
    fn exchange(&mut self, expected_req_id: u64) -> Result<(u8, u16), WardenDataError> {
        let max_tx = self.endpoint.tx().max_msg_len() as usize;
        if self.tx_buf.len() > max_tx {
            return Err(WardenDataError::MessageTooLarge {
                len: self.tx_buf.len(),
                max: max_tx,
            });
        }
        self.endpoint.send_blocking(&self.tx_buf, self.timeout)?;
        self.answer_pending = true;
        self.endpoint
            .recv_blocking(&mut self.rx_buf, self.timeout)?;
        let (hdr, _body) = decode_frame_header(&self.rx_buf)?;
        if hdr.msg_kind != MSG_KIND_RESPONSE {
            return Err(WardenDataError::Protocol(format!(
                "expected RVDR response kind ({MSG_KIND_RESPONSE}), got {}",
                hdr.msg_kind
            )));
        }
        if !is_supported_proto_version(hdr.version) {
            return Err(WardenDataError::UnsupportedVersion {
                found: hdr.version,
                min: MIN_WORKER_DATA_PROTO_VERSION,
                max: WORKER_DATA_PROTO_VERSION,
            });
        }
        if self.hello_done && hdr.version != self.negotiated_version {
            return Err(WardenDataError::UnsupportedVersion {
                found: hdr.version,
                min: self.negotiated_version,
                max: self.negotiated_version,
            });
        }
        if hdr.req_id != expected_req_id {
            return Err(WardenDataError::Protocol(format!(
                "RVDR req_id mismatch: expected {expected_req_id}, got {}",
                hdr.req_id
            )));
        }
        Ok((hdr.op_code, hdr.version))
    }
}
