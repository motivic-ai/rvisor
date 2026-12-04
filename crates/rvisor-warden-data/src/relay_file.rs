//! Guest-visible `/run/rvisor/data` character-device file bridged over `rvisor_ring::RingPair`
//! shared memory to a local `WorkerDataDaemon`.
//!
//! [`WorkerRelayDataFile`] implements [`rvisor_kernel_fs::FileOps`] at the same guest path
//! (`/run/rvisor/data`, [`DATA_FILE_KIND`], [`DATA_FILE_RDEV`]) as [`crate::DataFile`] and speaks
//! standard **`RVDT` v2** on guest `write(2)` / `read(2)`. Each open file description connects a
//! [`WardenDataClient`] session over `SCM_RIGHTS` + `rvisor_ring::RingPair`, executing same-worker
//! `Ring` and `Queue` RPCs directly over shared memory with zero TCP/network hops and zero wake
//! thread hops.
//!
//! ## Worker-Local `RVDT` v2 Behavioral Differences
//!
//! Compared to the regional `rvisor-infra-data` server, the worker-local shared-memory fast path
//! has the following intentional behavioral differences:
//!
//! - **`wait_ms` is ignored**: `RingFetch` and `QueueGet` execute synchronously against local
//!   shared memory and never long-poll; `wait_ms` is parsed for wire compatibility and ignored.
//! - **`FLAG_CANCEL` is ignored**: `FLAG_CANCEL` is accepted in the `RVDT` v2 flag mask for wire
//!   compatibility, but because local shared-memory RPCs complete immediately without in-flight
//!   server waits, it has no effect.
//! - **Per-sandbox `created` bit**: `CreateOrOpenObject`'s `created` response bit indicates
//!   whether *this sandbox* had not yet opened the object (per-sandbox grant tracking), rather
//!   than whether `WorkerDataDaemon` newly created the object across all sandboxes.
//! - **`from_seq > tail_seq` returns `InvalidArgument`**: `RingFetch` with an explicit `from_seq`
//!   (`from_seq != u64::MAX`) selects the start under the ring lock; seeking past
//!   `tail_seq` returns `STATUS_INVALID_ARGUMENT` rather than returning an empty batch or waiting.
//!
//! ## What an error status means for a write
//!
//! The rule of `rvisor-infra-data`'s `WIRE_PROTOCOL.md` section 3 holds on this path: `Timeout`
//! is the only status after which a request that changes state may have been applied. Neither hop
//! automatically resends a mutation whose outcome is unknown. The guest gets `Timeout` when
//!
//! - the data service answered `Timeout` itself (the reply is passed on unchanged);
//! - the daemon wrote the request to the data service and no usable answer came back (`RVDR`
//!   status 11, `OutcomeUnknown`);
//! - the request was put on the ring to the daemon and the ring failed, timed out, or returned
//!   something that is not the answer, before an answer was read. This covers worker-local
//!   `Ring` and `Queue` calls too.
//!
//! A request that was never handed over is `InternalError`: no daemon to connect to, a ring the
//! daemon had already closed, or a daemon that could not reach any data service (`RVDR`
//! status 8, `UpstreamUnavailable`). One case of it is still reported as `Timeout`: a ring that
//! stayed full until the wait ran out. After a transport failure the session is torn down and
//! the next request on the same file description reconnects.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, WaitQueue};
use rvisor_kernel_fs::{
    CreateInodeSpec, EpollRegistry, FileOpContext, FileOps, LookupFlags, OpenFlags, PollEvents,
    Stat, Vfs,
};
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::JobId;
use rvisor_ring::SpinPolicy;

use super::client::WardenDataClient;
use super::error::WardenDataError;
use super::guardian::LeaseGuardian;
use super::guest_file::{DATA_FILE_KIND, DATA_FILE_NAME, DATA_FILE_RDEV, MAX_CONNS};
use super::proto::{
    DEFAULT_WARDEN_SPIN_BUDGET, MAX_BATCH_ITEMS, MAX_NAME_LEN, RVDR_HEADER_LEN, SeekTarget,
};
use super::scope::{
    DataScope, ScopeState, UpstreamFrameFilter, is_guest_opcode, is_object_prefixed_opcode,
};

/// Fixed `RVDT` v2 frame header size in bytes.
const FRAME_HEADER_LEN: usize = 24;
const DATA_FRAME_MAGIC: [u8; 4] = *b"RVDT";
const DATA_PROTO_VERSION: u16 = 2;
/// Maximum permitted `RVDT` v2 frame payload length (16 MiB), checked before allocation.
const MAX_DATA_FRAME_LEN: u32 = 16 * 1024 * 1024;
/// Maximum queued unread reply bytes per connection before `write(2)` returns `EAGAIN`.
const MAX_RX_QUEUE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum tracked `(object_id -> spec)` or `(reader_name -> u64)` entries per sandbox file.
const MAX_TRACKED_ENTRIES: usize = 65_536;
/// Bounded retry window when reconnecting to a restarting `WorkerDataDaemon`.
const RECONNECT_RETRY_BUDGET: Duration = Duration::from_millis(250);
/// Sleep step between transient reconnect attempts during a daemon restart window.
const RECONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(5);
/// Per-attempt connect/handshake timeout during reconnect so a hung socket never wedges guest I/O.
const RECONNECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Default per-RPC timeout restored after a successful reconnect.
const STEADY_RPC_TIMEOUT: Duration = Duration::from_secs(10);

// `RVDT` v2 header flags.
const FLAG_RESPONSE: u16 = 0x0001;
const FLAG_DURABLE: u16 = 0x0002;
const FLAG_STREAM_END: u16 = 0x0008;
/// Matches `rvisor_infra_data::proto::FLAG_GRANT`.
const FLAG_GRANT: u16 = 0x0020;
const KNOWN_FLAGS_MASK: u16 = 0x001F | FLAG_GRANT;

// `RVDT` v2 status codes (`WIRE_PROTOCOL.md` Section 3).
const STATUS_OK: u16 = 0;
const STATUS_INVALID_FRAME: u16 = 1;
const STATUS_INVALID_ARGUMENT: u16 = 2;
const STATUS_NOT_FOUND: u16 = 3;
const STATUS_KIND_MISMATCH: u16 = 4;
const STATUS_RING_LAGGED: u16 = 6;
const STATUS_UNAUTHORIZED: u16 = 12;
const STATUS_TIMEOUT: u16 = 16;
const STATUS_INTERNAL_ERROR: u16 = 19;
const STATUS_DRAINING: u16 = 20;
const STATUS_FENCING_TOKEN_STALE: u16 = 21;

// `RVDT` v2 opcodes (`WIRE_PROTOCOL.md` Section 5).
const OP_HELLO: u16 = 0x0001;
const OP_PING: u16 = 0x0002;
const OP_CREATE_OR_OPEN: u16 = 0x0006;
const OP_RING_APPEND: u16 = 0x0101;
const OP_RING_FETCH: u16 = 0x0102;
const OP_RING_SEEK: u16 = 0x0103;
const OP_QUEUE_PUT: u16 = 0x0201;
const OP_QUEUE_GET: u16 = 0x0202;
const OP_QUEUE_ACK: u16 = 0x0203;
const OP_QUEUE_NACK: u16 = 0x0204;

/// High-bit disjoint namespace for worker-local shared-memory guest object IDs so they never
/// collide with upstream `rvisor-infra-data` object IDs (`1, 2, 3, ...`).
const LOCAL_OBJECT_ID_BIT: u64 = 1u64 << 62;
const LOCAL_OBJECT_ID_BASE: u64 = LOCAL_OBJECT_ID_BIT + 1;
/// `RVDR` `UpstreamRelay` wire overhead (`RVDR_HEADER_LEN` + `object_id: u64` + `len: u32`).
const RVDR_UPSTREAM_OVERHEAD: usize = RVDR_HEADER_LEN + 8 + 4;
/// `RVDR` `UpstreamReply` wire overhead (`RVDR_HEADER_LEN` + `reply_len: u32` + `RVDT` header).
const RVDR_UPSTREAM_REPLY_OVERHEAD: usize = RVDR_HEADER_LEN + 4 + FRAME_HEADER_LEN;

// `RVDT` v2 `ObjectKind` discriminants.
const OBJECT_KIND_RING: u8 = 1;
const OBJECT_KIND_QUEUE: u8 = 2;

/// Linux `ECONNRESET` (104), returned on the first `read` after clone detachment.
const ECONNRESET: Errno = Errno(104);
/// Linux `ETIMEDOUT` (110).
const ETIMEDOUT: Errno = Errno(110);

const DETACHED: PollEvents = PollEvents(
    PollEvents::IN.0
        | PollEvents::OUT.0
        | PollEvents::ERR.0
        | PollEvents::HUP.0
        | PollEvents::RDHUP.0,
);
const FAILED: PollEvents =
    PollEvents(PollEvents::IN.0 | PollEvents::OUT.0 | PollEvents::ERR.0 | PollEvents::HUP.0);

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
enum LocalObjectKind {
    Ring,
    Queue,
}

/// Tracked object specification retained per sandbox so open `/run/rvisor/data` handles can
/// seamlessly re-register Ring/Queue objects after a `WorkerDataDaemon` restart or upgrade while
/// preserving guest-visible `object_id` values.
#[derive(Clone, Debug)]
struct TrackedObjectSpec {
    kind: LocalObjectKind,
    canonical_key: String,
    capacity: u32,
    default_visibility_ms: u64,
}

impl TrackedObjectSpec {
    fn open(&self, client: &mut WardenDataClient) -> Result<u64, WardenDataError> {
        match self.kind {
            LocalObjectKind::Ring => client
                .ring_create_or_open(&self.canonical_key, self.capacity)
                .map(|info| info.ring_id),
            LocalObjectKind::Queue => client
                .queue_create_or_open(
                    &self.canonical_key,
                    self.capacity,
                    Duration::from_millis(self.default_visibility_ms),
                )
                .map(|info| info.queue_id),
        }
    }
}

struct ObjectRegistry {
    next_guest_id: u64,
    by_guest_id: HashMap<u64, TrackedObjectSpec>,
    by_key: HashMap<(LocalObjectKind, String), u64>,
    // One slot per unconfirmed name, shared by concurrent opens of that name.
    pending: HashMap<(LocalObjectKind, String), PendingCreate>,
}

#[derive(Default)]
struct PendingCreate {
    callers: usize,
    outcome_unknown: bool,
}

impl ObjectRegistry {
    fn new() -> Self {
        Self {
            next_guest_id: LOCAL_OBJECT_ID_BASE,
            by_guest_id: HashMap::new(),
            by_key: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    fn reserve_create(&mut self, key: &(LocalObjectKind, String)) -> bool {
        if self.by_key.contains_key(key) {
            return true;
        }
        if self.by_key.len() + self.pending.len() >= MAX_TRACKED_ENTRIES
            && !self.pending.contains_key(key)
        {
            return false;
        }
        self.pending.entry(key.clone()).or_default().callers += 1;
        true
    }

    fn failed_create(&mut self, key: &(LocalObjectKind, String), unknown: bool) {
        if let Some(slot) = self.pending.get_mut(key) {
            slot.callers -= 1;
            slot.outcome_unknown |= unknown;
            if slot.callers == 0 && !slot.outcome_unknown {
                self.pending.remove(key);
            }
        }
    }

    /// Record an opened object spec and return `(guest_object_id, created)` where `created` is
    /// `true` iff this sandbox had not yet opened `(kind, canonical_key)`.
    ///
    /// Prefers `initial_daemon_id` as the guest-visible `object_id` when unused (preserving
    /// daemon-wide distinct IDs across sandboxes), and allocates a non-colliding fallback ID if
    /// a post-restart daemon reuses an ID already assigned to another tracked object.
    fn record_object(&mut self, initial_daemon_id: u64, spec: TrackedObjectSpec) -> (u64, bool) {
        let key = (spec.kind, spec.canonical_key.clone());
        self.pending.remove(&key);
        if let Some(&existing_id) = self.by_key.get(&key) {
            return (existing_id, false);
        }
        let preferred_id = if initial_daemon_id != 0 && initial_daemon_id < LOCAL_OBJECT_ID_BIT {
            LOCAL_OBJECT_ID_BIT | initial_daemon_id
        } else {
            0
        };
        let guest_id = if preferred_id >= LOCAL_OBJECT_ID_BASE
            && !self.by_guest_id.contains_key(&preferred_id)
        {
            self.next_guest_id = self.next_guest_id.max(preferred_id.saturating_add(1));
            preferred_id
        } else {
            while self.by_guest_id.contains_key(&self.next_guest_id) {
                self.next_guest_id = self.next_guest_id.saturating_add(1);
            }
            let id = self.next_guest_id;
            self.next_guest_id = self.next_guest_id.saturating_add(1);
            id
        };
        self.by_key.insert(key, guest_id);
        self.by_guest_id.insert(guest_id, spec);
        (guest_id, true)
    }

    fn clear(&mut self) {
        self.by_guest_id.clear();
        self.by_key.clear();
        self.pending.clear();
    }
}

#[derive(Copy, Clone, Debug)]
struct ParsedHeader {
    raw_hdr: [u8; FRAME_HEADER_LEN],
    flags: u16,
    opcode: u16,
    stream_id: u64,
}

enum TxPhase {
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

struct RelayConnState {
    client: Option<WardenDataClient>,
    /// True while this open FD holds a reserved connection slot in `RelayShared::reserved_conns`
    /// (from `on_open` until `detach_for_clone_with_thread` or `remove`).
    slot_reserved: bool,
    /// True after a dead `WardenDataClient` was torn down due to daemon disconnect/restart and
    /// this open FD should transparently reconnect on the next guest request.
    needs_reconnect: bool,
    /// Per-connection mapping from guest-visible `object_id` -> current daemon `object_id`.
    client_object_ids: HashMap<u64, u64>,
    tx: TxPhase,
    rx: Vec<u8>,
    rx_start: usize,
    write_backpressure: bool,
    eof: bool,
    rx_err: Option<Errno>,
    detached: bool,
}

impl RelayConnState {
    fn new(client: WardenDataClient) -> Self {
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
    fn teardown_dead_client(&mut self, shared: &RelayShared) {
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
    fn ensure_connected(&mut self, shared: &RelayShared) -> Result<(), WardenDataError> {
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
    fn resolve_daemon_object_id(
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

    fn push_error_frame(&mut self, opcode: u16, stream_id: u64, status: u16, msg: &str) {
        append_error_frame(&mut self.rx, opcode, stream_id, status, msg);
    }

    fn push_ring_lagged_frame(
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

struct RelayConn {
    queue: Handle<WaitQueue>,
    state: Mutex<RelayConnState>,
}

impl RelayConn {
    fn state(&self) -> MutexGuard<'_, RelayConnState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(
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

    fn write(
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
                        let bad_header_msg = if version != DATA_PROTO_VERSION {
                            Some(format!("unsupported RVDT protocol version {version}"))
                        } else if (flags & !KNOWN_FLAGS_MASK) != 0 {
                            Some(format!(
                                "unknown RVDT frame flags 0x{:04x}",
                                flags & !KNOWN_FLAGS_MASK
                            ))
                        } else if (flags & FLAG_RESPONSE) != 0 {
                            Some("unexpected FLAG_RESPONSE on guest request".to_owned())
                        } else if (flags & FLAG_GRANT) != 0 {
                            Some("unexpected FLAG_GRANT on guest request".to_owned())
                        } else if status != STATUS_OK {
                            Some(format!("non-zero status {status} on guest request"))
                        } else {
                            None
                        };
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

    fn readiness(&self) -> PollEvents {
        self.state().events()
    }
}

struct RelayShared {
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
    relay_sock: PathBuf,
    job_id: JobId,
    /// Optional per-sandbox isolation scope (pinned namespace, upstream object/session grants,
    /// and optional `LeaseGuardian`). Present whenever `namespace` or a `DataScope` is configured.
    scope: Option<Arc<ScopeState>>,
    conns: RwLock<HashMap<u64, Arc<RelayConn>>>,
    /// Number of open FDs currently holding a live `WardenDataClient` (`st.client.is_some()`).
    active_conns: AtomicUsize,
    /// Number of non-detached open FDs (live OR awaiting reconnect), bounded by `MAX_CONNS`.
    reserved_conns: AtomicUsize,
    next_conn_id: AtomicU64,
    /// Sandbox-wide authorized `(guest_object_id -> TrackedObjectSpec)` opened via
    /// `CreateOrOpenObject`, enabling transparent re-registration after daemon restart/upgrade.
    objects: RwLock<ObjectRegistry>,
    /// Deterministic string -> `u64` mapping for `reader_id` and `consumer_id` strings.
    actor_ids: RwLock<HashMap<String, u64>>,
    next_actor_id: AtomicU64,
}

impl RelayShared {
    #[inline]
    const fn is_local_object(object_id: u64) -> bool {
        object_id >= LOCAL_OBJECT_ID_BASE
    }

    #[inline]
    fn namespace(&self) -> Option<&str> {
        self.scope.as_ref().map(|s| s.namespace())
    }

    #[inline]
    fn is_guardian_frozen(&self) -> bool {
        self.scope.as_ref().is_some_and(|s| s.is_guardian_frozen())
    }
    fn conn(&self, id: u64) -> Option<Arc<RelayConn>> {
        self.conns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
    }

    fn remove(&self, id: u64, thread: &RegisteredThread) {
        let conn = self
            .conns
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(conn) = conn {
            let (had_client, had_slot) = {
                let mut st = conn.state();
                st.needs_reconnect = false;
                st.client_object_ids.clear();
                let had_slot = std::mem::replace(&mut st.slot_reserved, false);
                let had_client = if let Some(mut client) = st.client.take() {
                    client.close();
                    true
                } else {
                    false
                };
                (had_client, had_slot)
            };
            if had_client {
                self.active_conns.fetch_sub(1, Ordering::AcqRel);
            }
            if had_slot {
                self.reserved_conns.fetch_sub(1, Ordering::AcqRel);
            }
            self.tasks.wait_table().destroy_queue(conn.queue, thread);
        }
    }

    fn notify(&self, conn: &RelayConn, ev: PollEvents, thread: &RegisteredThread) {
        let mut deferred = DeferredList::new();
        let _ = self
            .tasks
            .wait_table()
            .notify(conn.queue, ev.bits(), thread, &mut deferred);
        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
    }

    fn check_and_get_object(
        &self,
        guest_object_id: u64,
        expected: LocalObjectKind,
    ) -> Result<TrackedObjectSpec, (u16, String)> {
        let reg = self.objects.read().unwrap_or_else(|e| e.into_inner());
        match reg.by_guest_id.get(&guest_object_id) {
            None => Err((
                STATUS_UNAUTHORIZED,
                format!("object_id {guest_object_id} is not authorized for this sandbox"),
            )),
            Some(spec) if spec.kind != expected => Err((
                STATUS_KIND_MISMATCH,
                format!(
                    "object_id {guest_object_id} has kind {:?}, expected {expected:?}",
                    spec.kind
                ),
            )),
            Some(spec) => Ok(spec.clone()),
        }
    }

    fn snapshot_objects(&self) -> Vec<(u64, TrackedObjectSpec)> {
        let reg = self.objects.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<(u64, TrackedObjectSpec)> = reg
            .by_guest_id
            .iter()
            .map(|(&id, spec)| (id, spec.clone()))
            .collect();
        out.sort_by_key(|(id, _)| *id);
        out
    }

    fn resolve_actor_id(&self, name: &str) -> Result<u64, (u16, String)> {
        {
            let map = self.actor_ids.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&id) = map.get(name) {
                return Ok(id);
            }
        }
        let mut map = self.actor_ids.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = map.get(name) {
            return Ok(id);
        }
        if map.len() >= MAX_TRACKED_ENTRIES {
            return Err((
                STATUS_INVALID_ARGUMENT,
                "sandbox tracked reader/consumer ID limit reached".into(),
            ));
        }
        let id = self.next_actor_id.fetch_add(1, Ordering::Relaxed);
        map.insert(name.to_owned(), id);
        Ok(id)
    }

    fn clear_grants(&self) {
        self.objects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.actor_ids
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if let Some(ref scope) = self.scope {
            scope.clear_grants();
        }
    }
}

/// Guest-visible `/run/rvisor/data` [`FileOps`] backed by `rvisor_ring::RingPair` shared memory
/// to a local `WorkerDataDaemon`.
pub struct WorkerRelayDataFile {
    relay_sock: PathBuf,
    domain: Arc<QuiescenceDomain>,
    shared: Arc<RelayShared>,
}

impl WorkerRelayDataFile {
    /// Create and install `/run/rvisor/data` (or `<dir>/data`) in `vfs`, backed by the
    /// `WorkerDataDaemon` Unix handshake socket at `relay_sock`.
    pub fn install(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir: &[u8],
        relay_sock: impl Into<PathBuf>,
        job_id: JobId,
        namespace: Option<String>,
    ) -> Result<Arc<Self>, Errno> {
        let file = Self::new(vfs, relay_sock, job_id, namespace);
        Self::register_in_vfs(vfs, thread, fs_ctx, dir, file)
    }

    /// Create and install a scoped `/run/rvisor/data` (or `<dir>/data`) in `vfs` with an explicit
    /// [`DataScope`] (including optional pre-authorized objects and [`LeaseGuardian`]).
    pub fn install_scoped(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir: &[u8],
        relay_sock: impl Into<PathBuf>,
        job_id: JobId,
        scope: DataScope,
    ) -> Result<Arc<Self>, Errno> {
        let file = Self::new_scoped(vfs, relay_sock, job_id, scope);
        Self::register_in_vfs(vfs, thread, fs_ctx, dir, file)
    }

    fn register_in_vfs(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir: &[u8],
        file: Arc<Self>,
    ) -> Result<Arc<Self>, Errno> {
        vfs.register_file_ops(DATA_FILE_KIND, Arc::clone(&file) as Arc<dyn FileOps>);

        let mut prefix = Vec::with_capacity(dir.len());
        for comp in dir.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
            prefix.push(b'/');
            prefix.extend_from_slice(comp);
            match vfs.mkdir(thread, fs_ctx, &prefix, 0o755) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(e) => return Err(e),
            }
        }
        let at = vfs.lookup_path(thread, fs_ctx, dir, LookupFlags::MUST_BE_DIR)?;
        let spec = CreateInodeSpec::char_dev(0o666, DATA_FILE_RDEV, DATA_FILE_KIND, 0);
        let created = vfs
            .mounts()
            .get_fs_for_thread(thread, at.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.create_entry(thread, at.dentry, DATA_FILE_NAME, &spec, false));
        vfs.unpin_path(thread, at);
        created?;
        Ok(file)
    }

    /// Construct a [`WorkerRelayDataFile`] without creating a VFS directory entry.
    pub fn new(
        vfs: &Vfs,
        relay_sock: impl Into<PathBuf>,
        job_id: JobId,
        namespace: Option<String>,
    ) -> Arc<Self> {
        let scope = namespace.map(|ns| ScopeState::new(DataScope::new(ns)));
        Self::build(vfs, relay_sock.into(), job_id, scope)
    }

    /// Construct a scoped [`WorkerRelayDataFile`] with an explicit [`DataScope`] (including
    /// optional [`LeaseGuardian`] and pre-authorized upstream object IDs).
    pub fn new_scoped(
        vfs: &Vfs,
        relay_sock: impl Into<PathBuf>,
        job_id: JobId,
        scope: DataScope,
    ) -> Arc<Self> {
        Self::build(vfs, relay_sock.into(), job_id, Some(ScopeState::new(scope)))
    }

    fn build(
        vfs: &Vfs,
        relay_sock: PathBuf,
        job_id: JobId,
        scope: Option<Arc<ScopeState>>,
    ) -> Arc<Self> {
        let shared = Arc::new(RelayShared {
            tasks: Arc::clone(vfs.tasks()),
            epoll: Arc::clone(vfs.epoll_registry()),
            relay_sock: relay_sock.clone(),
            job_id,
            scope,
            conns: RwLock::new(HashMap::new()),
            active_conns: AtomicUsize::new(0),
            reserved_conns: AtomicUsize::new(0),
            next_conn_id: AtomicU64::new(1),
            objects: RwLock::new(ObjectRegistry::new()),
            actor_ids: RwLock::new(HashMap::new()),
            next_actor_id: AtomicU64::new(1),
        });
        Arc::new(Self {
            relay_sock,
            domain: Arc::clone(vfs.quiescence()),
            shared,
        })
    }

    /// Number of open file descriptions currently holding a live `WardenDataClient` session.
    pub fn open_count(&self) -> usize {
        self.shared.active_conns.load(Ordering::Acquire)
    }

    /// Number of open file description entries tracked in the connection table (including
    /// detached descriptions not yet closed by the guest).
    pub fn tracked_fd_count(&self) -> usize {
        self.shared
            .conns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Path to the local `WorkerDataDaemon` Unix handshake socket.
    pub fn relay_socket_path(&self) -> &Path {
        &self.relay_sock
    }

    /// Job identifier passed to `WorkerDataDaemon` during `RVDR` `Hello`.
    pub fn job_id(&self) -> JobId {
        self.shared.job_id
    }

    /// Pinned namespace, if configured.
    pub fn namespace(&self) -> Option<&str> {
        self.shared.namespace()
    }

    /// Attached [`LeaseGuardian`] when scoped with a guardian, or `None` otherwise.
    pub fn guardian(&self) -> Option<&Arc<LeaseGuardian>> {
        self.shared.scope.as_ref().and_then(|s| s.guardian())
    }

    /// Current `(allowed_objects, allowed_sessions)` upstream scope grant counts, or `(0, 0)` if
    /// unscoped.
    pub fn scope_grant_counts(&self) -> (usize, usize) {
        self.shared
            .scope
            .as_ref()
            .map_or((0, 0), |s| s.grant_counts())
    }

    /// Detach every open `/run/rvisor/data` shared-memory session and wipe all tracked object
    /// grants and per-connection buffers for snapshot/clone hygiene.
    ///
    /// Returns the number of live `WardenDataClient` sessions detached.
    pub fn detach_for_clone(&self) -> usize {
        let thread = self.domain.register();
        self.detach_for_clone_with_thread(&thread)
    }

    /// Alias for [`Self::detach_for_clone`], matching `DataFile::detach_for_clone` semantics so a
    /// cloned sandbox can cleanly drop all inherited `WardenDataClient` / `RingPair` connections
    /// without sharing a parent's `RingPair`.
    pub fn detach_all_connections(&self) -> usize {
        self.detach_for_clone()
    }

    /// Same as [`Self::detach_all_connections`], reusing the caller's [`RegisteredThread`].
    pub fn detach_all_connections_with_thread(&self, thread: &RegisteredThread) -> usize {
        self.detach_for_clone_with_thread(thread)
    }

    /// Same as [`Self::detach_for_clone`], reusing the caller's [`RegisteredThread`].
    pub fn detach_for_clone_with_thread(&self, thread: &RegisteredThread) -> usize {
        let mut detached = 0usize;
        let to_notify: Vec<Arc<RelayConn>> = {
            let conns_guard = self.shared.conns.write().unwrap_or_else(|e| e.into_inner());
            let conns: Vec<Arc<RelayConn>> = conns_guard.values().cloned().collect();

            for conn in &conns {
                let mut st = conn.state();
                let had = if let Some(mut client) = st.client.take() {
                    client.close();
                    self.shared.active_conns.fetch_sub(1, Ordering::AcqRel);
                    detached += 1;
                    true
                } else {
                    false
                };
                if std::mem::replace(&mut st.slot_reserved, false) {
                    self.shared.reserved_conns.fetch_sub(1, Ordering::AcqRel);
                }
                let was_active = had || st.needs_reconnect;
                st.needs_reconnect = false;
                st.client_object_ids.clear();
                st.tx = TxPhase::Poisoned;
                st.rx.clear();
                st.rx.shrink_to_fit();
                st.rx_start = 0;
                st.write_backpressure = false;
                st.eof = true;
                st.detached = true;
                if was_active {
                    st.rx_err = Some(ECONNRESET);
                }
            }

            self.shared.clear_grants();
            conns
        };

        for conn in to_notify {
            self.shared.notify(&conn, DETACHED, thread);
        }

        detached
    }

    /// Create a fresh [`WorkerRelayDataFile`] for a cloned sandbox backed by the same local
    /// `WorkerDataDaemon` socket path, with zero inherited shared-memory sessions, buffers, or
    /// object grants.
    ///
    /// If `new_namespace` is `Some(ns)`, pins the clone to `ns`; if `None`, preserves the
    /// parent's namespace pinning (if any).
    pub fn clone_for_new_sandbox(
        &self,
        vfs: &Vfs,
        new_job_id: JobId,
        new_namespace: Option<String>,
    ) -> Arc<Self> {
        let namespace = new_namespace.or_else(|| self.namespace().map(str::to_owned));
        Self::new(vfs, self.relay_sock.clone(), new_job_id, namespace)
    }

    fn conn(&self, ctx: &FileOpContext<'_>) -> Result<Arc<RelayConn>, Errno> {
        self.shared.conn(ctx.backend_aux).ok_or(Errno::EBADF)
    }
}

impl FileOps for WorkerRelayDataFile {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        self.conn(ctx)?.read(buf, &self.shared, ctx.thread)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        self.conn(ctx)?.write(data, &self.shared, ctx.thread)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        self.conn(ctx).map_or(FAILED, |c| c.readiness())
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        self.shared
            .conn(ctx.backend_aux)
            .map_or_else(Vec::new, |c| vec![c.queue])
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        ctx.fs.ok_or(Errno::EBADF)?.stat_inode(ctx.inode)
    }

    fn on_open(
        &self,
        thread: &RegisteredThread,
        inode_backend_id: u64,
        _flags: OpenFlags,
    ) -> Result<(u64, u64), Errno> {
        let mut conns = self.shared.conns.write().unwrap_or_else(|e| e.into_inner());
        if self.shared.reserved_conns.load(Ordering::Acquire) >= MAX_CONNS {
            return Err(Errno::ENFILE);
        }
        let client = WardenDataClient::connect_unix(&self.relay_sock, self.shared.job_id)
            .map_err(warden_err_to_errno)?;
        let waits = self.shared.tasks.wait_table();
        let queue = waits.create_queue(thread).map_err(|_| Errno::ENOMEM)?;
        let id = self.shared.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let conn = Arc::new(RelayConn {
            queue,
            state: Mutex::new(RelayConnState::new(client)),
        });
        conns.insert(id, conn);
        self.shared.reserved_conns.fetch_add(1, Ordering::AcqRel);
        self.shared.active_conns.fetch_add(1, Ordering::AcqRel);
        Ok((inode_backend_id, id))
    }

    fn abort_open(&self, thread: &RegisteredThread, _backend_id: u64, backend_aux: u64) {
        self.shared.remove(backend_aux, thread);
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.shared.remove(ctx.backend_aux, ctx.thread);
    }
}

fn warden_err_to_errno(err: WardenDataError) -> Errno {
    match err {
        WardenDataError::Io(e) => e.raw_os_error().map_or(Errno::EIO, Errno),
        WardenDataError::TimedOut => ETIMEDOUT,
        WardenDataError::Closed => ECONNRESET,
        _ => Errno::EIO,
    }
}

// ---------------------------------------------------------------------------
// RVDT v2 Frame Dispatch -> WardenDataClient (RingPair shared memory)
// ---------------------------------------------------------------------------

#[inline]
fn peek_leading_object_id(payload: &[u8]) -> Option<u64> {
    let bytes: [u8; 8] = payload.get(0..8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

fn dispatch_frame(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let op = hdr.opcode;

    match op {
        OP_HELLO => handle_hello(st, shared, hdr, payload),
        OP_PING => handle_ping(st, shared, hdr, payload),
        OP_CREATE_OR_OPEN => handle_create_or_open(st, shared, hdr, payload),
        OP_RING_APPEND => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_ring_append(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_RING_FETCH => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_ring_fetch(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_RING_SEEK => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_ring_seek(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_QUEUE_PUT => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_queue_put(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_QUEUE_GET => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_queue_get(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_QUEUE_ACK => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_queue_ack(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_QUEUE_NACK => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_queue_nack(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        _ => handle_upstream_relay(st, shared, hdr, payload),
    }
}

/// The data service's reads, as `rvisor_worker_data::upstream::is_pure_read_opcode` has them
/// (this crate does not link that one). An unusable answer to a read is a protocol error, not
/// an unknown outcome.
const fn is_pure_read_opcode(opcode: u16) -> bool {
    matches!(
        opcode,
        OP_HELLO
            | OP_PING
            | 0x0008 // ListObjects
            | 0x000A // BlobRoots
            | 0x000C // OpenObject
            | 0x000D // ObjectScan
            | 0x0104 // RingStats
            | 0x0206 // QueueStats
            | 0x0207 // QueuePeek
            | 0x0301 // DictGet
            | 0x0305 // DictKeys
            | 0x0307 // DictLen
            | 0x0309 // DictScan
            | 0x0402 // CounterGet
            | 0x0504 // LockCheck
            | 0x0602 // FutureAwait
    )
}

fn validate_upstream_reply(request: ParsedHeader, reply: &[u8]) -> bool {
    if reply.len() < FRAME_HEADER_LEN {
        return false;
    }
    if reply[0..4] != DATA_FRAME_MAGIC {
        return false;
    }
    let version = u16::from_le_bytes([reply[4], reply[5]]);
    let flags = u16::from_le_bytes([reply[6], reply[7]]);
    let payload_len = u32::from_le_bytes([reply[20], reply[21], reply[22], reply[23]]) as usize;
    let status = u16::from_le_bytes([reply[10], reply[11]]);
    let opcode = u16::from_le_bytes([reply[8], reply[9]]);
    let stream_id = u64::from_le_bytes(reply[12..20].try_into().unwrap());
    let answers_request = opcode == request.opcode && stream_id == request.stream_id;
    let drain_notice = status == STATUS_DRAINING && opcode == OP_PING && stream_id == 0;
    version == DATA_PROTO_VERSION
        && (answers_request || drain_notice)
        && flags & !KNOWN_FLAGS_MASK == 0
        && flags & FLAG_STREAM_END != 0
        && status <= STATUS_FENCING_TOKEN_STALE
        && payload_len <= MAX_DATA_FRAME_LEN as usize
        && (flags & FLAG_RESPONSE) != 0
        && FRAME_HEADER_LEN.checked_add(payload_len) == Some(reply.len())
}

/// Constrain a relayed `QueueGet` request's response payload to what fits in the warden-to-worker
/// shared-memory ring (`worker_max`), appending or clamping the optional trailing `max_bytes: u32`.
fn apply_queue_get_ring_budget(raw_frame: &mut Vec<u8>, payload: &[u8], worker_max: usize) {
    if worker_max == 0 || worker_max >= RVDR_UPSTREAM_REPLY_OVERHEAD + MAX_DATA_FRAME_LEN as usize {
        return;
    }
    let mut r = RvdtReader::new(payload);
    let parsed = (|| -> WireResult<Option<u32>> {
        let _object_id = r.get_u64()?;
        let _consumer_id = r.get_str()?;
        let _max_items = r.get_u32()?;
        let _wait_ms = r.get_u32()?;
        let _visibility_timeout_ms = r.get_u64()?;
        let _auto_ack = r.get_bool_u8("auto_ack")?;
        let guest_max_bytes = if r.remaining() > 0 {
            Some(r.get_u32()?)
        } else {
            None
        };
        r.expect_eof()?;
        Ok(guest_max_bytes)
    })();
    let Ok(guest_max_bytes) = parsed else {
        return;
    };
    let ring_budget = worker_max
        .saturating_sub(RVDR_UPSTREAM_REPLY_OVERHEAD)
        .min(MAX_DATA_FRAME_LEN as usize)
        .max(1) as u32;
    match guest_max_bytes {
        None => {
            raw_frame.extend_from_slice(&ring_budget.to_le_bytes());
            let new_payload_len = (payload.len() + 4) as u32;
            raw_frame[20..24].copy_from_slice(&new_payload_len.to_le_bytes());
        }
        Some(0) => {
            let start = raw_frame.len() - 4;
            raw_frame[start..].copy_from_slice(&ring_budget.to_le_bytes());
        }
        Some(guest) if guest > ring_budget => {
            let start = raw_frame.len() - 4;
            raw_frame[start..].copy_from_slice(&ring_budget.to_le_bytes());
        }
        Some(_) => {}
    }
}

fn handle_upstream_relay(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut raw_frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    raw_frame.extend_from_slice(&hdr.raw_hdr);
    raw_frame.extend_from_slice(payload);

    let (target_object_id, scope_action) = if let Some(ref scope) = shared.scope {
        match UpstreamFrameFilter::check_upstream_request(scope, &raw_frame) {
            Ok(action) => (action.target_object_id, Some(action)),
            Err(err_frame) => {
                st.rx.extend_from_slice(&err_frame);
                return;
            }
        }
    } else {
        let oid = if is_object_prefixed_opcode(hdr.opcode) {
            peek_leading_object_id(payload).unwrap_or(0)
        } else {
            0
        };
        (oid, None)
    };

    if let Err(err) = st.ensure_connected(shared) {
        handle_client_error(st, shared, hdr, err);
        return;
    }
    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let worker_max = client.worker_max_msg_len() as usize;
    if hdr.opcode == OP_QUEUE_GET {
        apply_queue_get_ring_budget(&mut raw_frame, payload, worker_max);
    }

    if worker_max > 0 && raw_frame.len().saturating_add(RVDR_UPSTREAM_OVERHEAD) > worker_max {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            &format!(
                "upstream RVDT frame ({} bytes) exceeds shared-memory ring max message size ({worker_max} bytes)",
                raw_frame.len()
            ),
        );
        return;
    }

    let reply = match client.upstream_relay(target_object_id, &raw_frame) {
        Ok(bytes) => bytes,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    if !validate_upstream_reply(hdr, &reply) {
        let status = if is_pure_read_opcode(hdr.opcode) {
            STATUS_INVALID_ARGUMENT
        } else {
            STATUS_TIMEOUT
        };
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            status,
            "malformed RVDT reply frame from upstream relay",
        );
        return;
    }

    if let (Some(scope), Some(action)) = (&shared.scope, scope_action) {
        UpstreamFrameFilter::observe_upstream_reply(scope, action, &reply);
    }
    st.rx.extend_from_slice(&reply);
}

fn handle_hello(st: &mut RelayConnState, shared: &RelayShared, hdr: ParsedHeader, payload: &[u8]) {
    let mut r = RvdtReader::new(payload);
    let parsed = (|| -> Result<(u16, u16), (u16, String)> {
        let min_ver = r.get_u16()?;
        let max_ver = r.get_u16()?;
        let _client_name = r.get_str()?;
        r.expect_eof()?;
        Ok((min_ver, max_ver))
    })();
    let (min_ver, max_ver) = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };
    if min_ver > max_ver || DATA_PROTO_VERSION < min_ver || DATA_PROTO_VERSION > max_ver {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            &format!("no mutually supported RVDT version in {min_ver}..={max_ver}"),
        );
        return;
    }
    if let Err(err) = st.ensure_connected(shared) {
        handle_client_error(st, shared, hdr, err);
        return;
    }
    let max_frame_bytes = st.client.as_ref().map_or(MAX_DATA_FRAME_LEN, |c| {
        let w = c.worker_max_msg_len();
        if w == 0 {
            MAX_DATA_FRAME_LEN
        } else {
            w.min(MAX_DATA_FRAME_LEN)
        }
    });
    let region_name = b"local-shm";
    // negotiated_ver: u16 + region_id: u32 + region_name: str + server_id: u64 + max_frame_bytes: u32
    let body_len = 2 + 4 + (4 + region_name.len()) + 8 + 4;
    append_rvdt_header(
        &mut st.rx,
        hdr.opcode,
        STATUS_OK,
        hdr.stream_id,
        body_len as u32,
    );
    st.rx.extend_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
    st.rx.extend_from_slice(&0u32.to_le_bytes());
    st.rx
        .extend_from_slice(&(region_name.len() as u32).to_le_bytes());
    st.rx.extend_from_slice(region_name);
    // Local shm relay has no regional server_id (matching region_id = 0); do not fold or truncate
    // job_id into this u64 — the guest reads the full 80-bit JobId from meta/job_id.
    st.rx.extend_from_slice(&0u64.to_le_bytes());
    st.rx.extend_from_slice(&max_frame_bytes.to_le_bytes());
}

fn handle_ping(st: &mut RelayConnState, shared: &RelayShared, hdr: ParsedHeader, payload: &[u8]) {
    let mut r = RvdtReader::new(payload);
    let nonce = match (|| -> Result<u64, (u16, String)> {
        let n = r.get_u64()?;
        r.expect_eof()?;
        Ok(n)
    })() {
        Ok(n) => n,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };
    if let Err(err) = st.ensure_connected(shared) {
        handle_client_error(st, shared, hdr, err);
        return;
    }
    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };
    if let Err(err) = client.ping() {
        handle_call_error(st, shared, hdr, err);
        return;
    }
    let now_ms = unix_now_ms();
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 16);
    st.rx.extend_from_slice(&nonce.to_le_bytes());
    st.rx.extend_from_slice(&now_ms.to_le_bytes());
}

type WireResult<T> = Result<T, (u16, String)>;

struct CreateOrOpenParsed<'a> {
    kind: u8,
    namespace: &'a str,
    name: &'a str,
    session_id: u64,
    consistency: u8,
    durable_default: bool,
    capacity: u64,
    ttl_ms: u64,
}

struct RingFetchParsed<'a> {
    object_id: u64,
    reader_id: &'a str,
    from_seq: u64,
    max_items: u32,
    max_bytes: u32,
}

struct QueueGetParsed<'a> {
    object_id: u64,
    consumer_id: &'a str,
    max_items: u32,
    visibility_timeout_ms: u64,
    auto_ack: bool,
}

/// Returns None when capacity is exhausted, before publishing a request to the daemon.
fn open_reserved_object(
    objects: &RwLock<ObjectRegistry>,
    client: &mut WardenDataClient,
    spec: TrackedObjectSpec,
) -> Result<Option<(u64, u64, bool)>, WardenDataError> {
    let key = (spec.kind, spec.canonical_key.clone());
    if !objects
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .reserve_create(&key)
    {
        return Ok(None);
    }
    let opened = spec.open(client);
    let mut registry = objects.write().unwrap_or_else(|e| e.into_inner());
    match opened {
        Ok(id) => {
            let (guest_id, created) = registry.record_object(id, spec);
            Ok(Some((guest_id, id, created)))
        }
        Err(err) => {
            registry.failed_create(
                &key,
                client.answer_lost() || matches!(err, WardenDataError::UpstreamOutcomeUnknown(_)),
            );
            Err(err)
        }
    }
}

fn handle_create_or_open(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut r = RvdtReader::new(payload);
    let parsed: WireResult<CreateOrOpenParsed<'_>> = (|| {
        let kind = r.get_u8()?;
        let namespace = r.get_str()?;
        let name = r.get_str()?;
        let session_id = r.get_u64()?;
        let consistency = r.get_u8()?;
        let durable_default = r.get_bool_u8("durable_default")?;
        let capacity = r.get_u64()?;
        let _max_bytes = r.get_u64()?;
        let ttl_ms = r.get_u64()?;
        let _obj_flags = r.get_u32()?;
        let _min_val = r.get_opt_i64()?;
        let _max_val = r.get_opt_i64()?;
        let _home_region = r.get_str()?;
        r.expect_eof()?;
        Ok(CreateOrOpenParsed {
            kind,
            namespace,
            name,
            session_id,
            consistency,
            durable_default,
            capacity,
            ttl_ms,
        })
    })();

    let CreateOrOpenParsed {
        kind,
        namespace,
        name,
        session_id,
        consistency,
        durable_default,
        capacity,
        ttl_ms,
    } = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    // Route regional / stateful / durable / global / unnamed / session-scoped objects through
    // the upstream relay (`WorkerDataDaemon` -> `SocketDataUpstreamRelay` -> `rvisor-infra-data`),
    // keeping local ephemeral named Ring/Queue on the zero-hop shared-memory fast path.
    let use_local_shm = (hdr.flags & FLAG_DURABLE) == 0
        && matches!(kind, OBJECT_KIND_RING | OBJECT_KIND_QUEUE)
        && !durable_default
        && consistency == 0
        && !name.is_empty()
        && session_id == 0;
    if !use_local_shm {
        handle_upstream_relay(st, shared, hdr, payload);
        return;
    }

    if let Some(pinned_ns) = shared.namespace()
        && namespace != pinned_ns
    {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_UNAUTHORIZED,
            &format!("namespace '{namespace}' is not authorized for this sandbox"),
        );
        return;
    }

    let Ok(cap_u32) = u32::try_from(capacity) else {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "capacity exceeds u32::MAX",
        );
        return;
    };

    // Length-prefixed canonical key so `("a:b", "c")` -> `"3:a:b:c"` and
    // `("a", "b:c")` -> `"1:a:b:c"` can never collide.
    let canonical_key = canonical_object_key(namespace, name);
    if canonical_key.len() > MAX_NAME_LEN {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "qualified object name exceeds maximum length",
        );
        return;
    }

    let local_kind = match kind {
        OBJECT_KIND_RING => LocalObjectKind::Ring,
        OBJECT_KIND_QUEUE => LocalObjectKind::Queue,
        _ => unreachable!("filtered by use_local_shm"),
    };

    if let Err(err) = st.ensure_connected(shared) {
        handle_client_error(st, shared, hdr, err);
        return;
    }
    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let spec = TrackedObjectSpec {
        kind: local_kind,
        canonical_key,
        capacity: cap_u32,
        default_visibility_ms: if local_kind == LocalObjectKind::Queue {
            ttl_ms
        } else {
            0
        },
    };
    let (guest_object_id, daemon_object_id, created) =
        match open_reserved_object(&shared.objects, client, spec) {
            Ok(Some(ids)) => ids,
            Ok(None) => {
                st.push_error_frame(
                    hdr.opcode,
                    hdr.stream_id,
                    STATUS_INTERNAL_ERROR,
                    "sandbox tracked object limit reached",
                );
                return;
            }
            Err(err) => {
                handle_call_error(st, shared, hdr, err);
                return;
            }
        };
    st.client_object_ids
        .insert(guest_object_id, daemon_object_id);

    // object_id: u64 + created: u8 + kind: u8 + consistency: u8 + read_token: u128 + write_token: u128
    const RESP_LEN: u32 = 8 + 1 + 1 + 1 + 16 + 16;
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, RESP_LEN);
    st.rx.extend_from_slice(&guest_object_id.to_le_bytes());
    st.rx.push(u8::from(created));
    st.rx.push(kind);
    st.rx.push(0); // Consistency::Regional
    st.rx.extend_from_slice(&0u128.to_le_bytes());
    st.rx.extend_from_slice(&0u128.to_le_bytes());
}

fn handle_ring_append(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    if (hdr.flags & FLAG_DURABLE) != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "FLAG_DURABLE is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let mut r = RvdtReader::new(payload);
    let parsed: WireResult<(u64, Vec<&[u8]>)> = (|| {
        let object_id = r.get_u64()?;
        let count = r.get_checked_count(4)?;
        if count > MAX_BATCH_ITEMS {
            return Err((
                STATUS_INVALID_ARGUMENT,
                format!("batch count {count} exceeds maximum {MAX_BATCH_ITEMS}"),
            ));
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            items.push(r.get_bytes()?);
        }
        r.expect_eof()?;
        Ok((object_id, items))
    })();

    let (object_id, items) = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Ring) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let ack = match client.ring_append_batch(daemon_id, &items) {
        Ok(a) => a,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    // first_seq: u64, last_seq: u64, tail_seq: u64
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 24);
    st.rx.extend_from_slice(&ack.first_seq.to_le_bytes());
    st.rx.extend_from_slice(&ack.last_seq.to_le_bytes());
    st.rx.extend_from_slice(&ack.tail_seq.to_le_bytes());
}

fn handle_ring_fetch(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut r = RvdtReader::new(payload);
    let parsed: WireResult<RingFetchParsed<'_>> = (|| {
        let object_id = r.get_u64()?;
        let reader_id = r.get_str()?;
        let from_seq = r.get_u64()?;
        let max_items = r.get_u32()?;
        let max_bytes = r.get_u32()?;
        let _wait_ms = r.get_u32()?;
        r.expect_eof()?;
        Ok(RingFetchParsed {
            object_id,
            reader_id,
            from_seq,
            max_items,
            max_bytes,
        })
    })();

    let RingFetchParsed {
        object_id,
        reader_id,
        from_seq,
        max_items,
        max_bytes,
    } = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Ring) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let reader_u64 = match shared.resolve_actor_id(reader_id) {
        Ok(id) => id,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let frame_start = st.rx.len();
    // Reserve 24-byte RVDT header + next_seq(8) + tail_seq(8) + count(4) = 44 bytes.
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 0);
    let body_start = st.rx.len();
    st.rx.extend_from_slice(&[0u8; 20]);

    let rx = &mut st.rx;
    let fetch_res = client.ring_fetch_from(
        daemon_id,
        reader_u64,
        from_seq,
        max_items,
        max_bytes,
        |seq, item_bytes| {
            rx.extend_from_slice(&seq.to_le_bytes());
            rx.extend_from_slice(&(item_bytes.len() as u32).to_le_bytes());
            rx.extend_from_slice(item_bytes);
        },
    );

    match fetch_res {
        Ok(meta) => {
            let body_len = st.rx.len() - body_start;
            if body_len > MAX_DATA_FRAME_LEN as usize {
                st.rx.truncate(frame_start);
                st.push_error_frame(
                    hdr.opcode,
                    hdr.stream_id,
                    STATUS_TIMEOUT,
                    &format!(
                        "ring fetch response length {body_len} exceeds maximum RVDT frame size {MAX_DATA_FRAME_LEN}"
                    ),
                );
                return;
            }
            st.rx[frame_start + 20..frame_start + 24]
                .copy_from_slice(&(body_len as u32).to_le_bytes());
            st.rx[body_start..body_start + 8].copy_from_slice(&meta.next_seq.to_le_bytes());
            st.rx[body_start + 8..body_start + 16].copy_from_slice(&meta.tail_seq.to_le_bytes());
            st.rx[body_start + 16..body_start + 20]
                .copy_from_slice(&(meta.count as u32).to_le_bytes());
        }
        Err(err) => {
            st.rx.truncate(frame_start);
            handle_call_error(st, shared, hdr, err);
        }
    }
}

fn handle_ring_seek(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut r = RvdtReader::new(payload);
    let parsed = (|| -> Result<(u64, &str, u64), (u16, String)> {
        let object_id = r.get_u64()?;
        let reader_id = r.get_str()?;
        let target_seq = r.get_u64()?;
        r.expect_eof()?;
        Ok((object_id, reader_id, target_seq))
    })();

    let (object_id, reader_id, target_seq) = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Ring) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let reader_u64 = match shared.resolve_actor_id(reader_id) {
        Ok(id) => id,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let target = match target_seq {
        u64::MAX => SeekTarget::Tail,
        v if v == u64::MAX - 1 => SeekTarget::Earliest,
        seq => SeekTarget::Exact(seq),
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let ack = match client.ring_seek(daemon_id, reader_u64, target) {
        Ok(a) => a,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    // new_cursor: u64, earliest_seq: u64, tail_seq: u64
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 24);
    st.rx.extend_from_slice(&ack.cursor.to_le_bytes());
    st.rx.extend_from_slice(&ack.earliest_seq.to_le_bytes());
    st.rx.extend_from_slice(&ack.tail_seq.to_le_bytes());
}

fn handle_queue_put(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    if (hdr.flags & FLAG_DURABLE) != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "FLAG_DURABLE is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let mut r = RvdtReader::new(payload);
    let parsed: WireResult<(u64, u64, Vec<&[u8]>)> = (|| {
        let object_id = r.get_u64()?;
        let max_wait_ms = r.get_u64()?;
        let count = r.get_checked_count(4)?;
        if count > MAX_BATCH_ITEMS {
            return Err((
                STATUS_INVALID_ARGUMENT,
                format!("batch count {count} exceeds maximum {MAX_BATCH_ITEMS}"),
            ));
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            items.push(r.get_bytes()?);
        }
        r.expect_eof()?;
        Ok((object_id, max_wait_ms, items))
    })();

    let (object_id, max_wait_ms, items) = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };
    if max_wait_ms != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "max_wait_ms is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Queue) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let ack = match client.queue_put_batch(daemon_id, &items) {
        Ok(a) => a,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    let last_seq = if ack.count == 0 {
        ack.first_seq
    } else {
        ack.first_seq.saturating_add((ack.count as u64) - 1)
    };
    let backlog = ack.depth as u64;

    // first_seq: u64, last_seq: u64, backlog: u64
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 24);
    st.rx.extend_from_slice(&ack.first_seq.to_le_bytes());
    st.rx.extend_from_slice(&last_seq.to_le_bytes());
    st.rx.extend_from_slice(&backlog.to_le_bytes());
}

fn handle_queue_get(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    if (hdr.flags & FLAG_DURABLE) != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "FLAG_DURABLE is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let mut r = RvdtReader::new(payload);
    let parsed: WireResult<QueueGetParsed<'_>> = (|| {
        let object_id = r.get_u64()?;
        let consumer_id = r.get_str()?;
        let max_items = r.get_u32()?;
        let _wait_ms = r.get_u32()?;
        let visibility_timeout_ms = r.get_u64()?;
        let auto_ack = r.get_bool_u8("auto_ack")?;
        let max_bytes = if r.remaining() > 0 { r.get_u32()? } else { 0 };
        r.expect_eof()?;
        if max_bytes != 0 {
            return Err((
                STATUS_INVALID_ARGUMENT,
                "max_bytes is not supported on worker-local shared-memory fast path".into(),
            ));
        }
        Ok(QueueGetParsed {
            object_id,
            consumer_id,
            max_items,
            visibility_timeout_ms,
            auto_ack,
        })
    })();

    let QueueGetParsed {
        object_id,
        consumer_id,
        max_items,
        visibility_timeout_ms,
        auto_ack,
    } = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Queue) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let consumer_u64 = match shared.resolve_actor_id(consumer_id) {
        Ok(id) => id,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let mut deliveries = match client.queue_get(
        daemon_id,
        consumer_u64,
        max_items,
        Duration::from_millis(visibility_timeout_ms),
    ) {
        Ok(d) => d,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    // count: u32 + count * (delivery_id: u64, seq: u64, attempts: u32, payload: bytes)
    let mut body_len = 4usize;
    for d in &deliveries {
        body_len += 8 + 8 + 4 + 4 + d.payload.len();
    }
    if body_len > MAX_DATA_FRAME_LEN as usize {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_TIMEOUT,
            "claimed deliveries exceed the guest frame limit",
        );
        return;
    }

    if auto_ack && !deliveries.is_empty() {
        let ids: Vec<u64> = deliveries.iter().map(|d| d.delivery_id).collect();
        match client.queue_ack(daemon_id, &ids) {
            Ok(count) if count as usize == ids.len() => {}
            Ok(_) => {
                st.push_error_frame(
                    hdr.opcode,
                    hdr.stream_id,
                    STATUS_TIMEOUT,
                    "not all claimed deliveries were acknowledged",
                );
                return;
            }
            Err(err) => {
                // The claim took effect, even if this acknowledgement never reached the ring.
                if client.answer_lost() || err.is_transport_error() {
                    st.teardown_dead_client(shared);
                }
                st.push_error_frame(
                    hdr.opcode,
                    hdr.stream_id,
                    STATUS_TIMEOUT,
                    &format!("queue claimed deliveries before acknowledgement failed: {err}"),
                );
                return;
            }
        }
        for d in &mut deliveries {
            d.delivery_id = 0;
        }
    }

    append_rvdt_header(
        &mut st.rx,
        hdr.opcode,
        STATUS_OK,
        hdr.stream_id,
        body_len as u32,
    );
    st.rx
        .extend_from_slice(&(deliveries.len() as u32).to_le_bytes());
    for d in &deliveries {
        st.rx.extend_from_slice(&d.delivery_id.to_le_bytes());
        st.rx.extend_from_slice(&d.seq.to_le_bytes());
        st.rx.extend_from_slice(&d.attempts.to_le_bytes());
        st.rx
            .extend_from_slice(&(d.payload.len() as u32).to_le_bytes());
        st.rx.extend_from_slice(&d.payload);
    }
}

fn handle_queue_ack(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    if (hdr.flags & FLAG_DURABLE) != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "FLAG_DURABLE is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let (object_id, ids) = match parse_delivery_id_req(payload) {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Queue) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let acked = match client.queue_ack(daemon_id, &ids) {
        Ok(n) => n,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 4);
    st.rx.extend_from_slice(&acked.to_le_bytes());
}

fn handle_queue_nack(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    if (hdr.flags & FLAG_DURABLE) != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "FLAG_DURABLE is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let (object_id, ids) = match parse_delivery_id_req(payload) {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Queue) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let requeued = match client.queue_nack(daemon_id, &ids) {
        Ok(n) => n,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 4);
    st.rx.extend_from_slice(&requeued.to_le_bytes());
}

fn parse_delivery_id_req(payload: &[u8]) -> Result<(u64, Vec<u64>), (u16, String)> {
    let mut r = RvdtReader::new(payload);
    let object_id = r.get_u64()?;
    let count = r.get_checked_count(8)?;
    if count > MAX_BATCH_ITEMS {
        return Err((
            STATUS_INVALID_ARGUMENT,
            format!("delivery_id count {count} exceeds maximum {MAX_BATCH_ITEMS}"),
        ));
    }
    let mut ids = Vec::with_capacity(count);
    for _ in 0..count {
        ids.push(r.get_u64()?);
    }
    r.expect_eof()?;
    Ok((object_id, ids))
}

/// Handle an error returned by `WardenDataClient` before the guest's request was handed to the
/// daemon: connecting, reconnecting, or opening the object again. Nothing was applied.
///
/// On any transport failure (`Closed`, `TimedOut`, `Io`, `Ring`), immediately tears down the dead
/// `WardenDataClient` (releasing its `RingPair` FDs and shared memory) and marks the connection
/// needing reconnect. Emits a clean `RVDT` error frame so the guest never wedges.
fn handle_client_error(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    err: WardenDataError,
) {
    if err.is_transport_error() {
        st.teardown_dead_client(shared);
    }
    push_warden_error(st, hdr, err);
}

/// Handle an error returned by the call that carries the guest's request to the daemon.
///
/// Once the request is on the ring the daemon may have carried it out. Unless the daemon then
/// answered with an error of its own, the guest is told `Timeout`, the status whose outcome is
/// unknown, and the request is not sent again: the ring failed or timed out, or what came back
/// could not be read as the answer. A request that never reached the ring is reported as before.
fn handle_call_error(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    err: WardenDataError,
) {
    if !st.client.as_ref().is_some_and(|c| c.answer_lost()) {
        return handle_client_error(st, shared, hdr, err);
    }
    st.teardown_dead_client(shared);
    let msg = format!("worker data relay took the request and its answer was lost: {err}");
    st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_TIMEOUT, &msg);
}

fn push_warden_error(st: &mut RelayConnState, hdr: ParsedHeader, err: WardenDataError) {
    match err {
        WardenDataError::RingLagged {
            requested_seq,
            earliest_seq,
            tail_seq,
        } => {
            st.push_ring_lagged_frame(
                hdr.opcode,
                hdr.stream_id,
                requested_seq,
                earliest_seq,
                tail_seq,
            );
        }
        WardenDataError::InvalidRequest(msg) | WardenDataError::Protocol(msg) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INVALID_ARGUMENT, &msg);
        }
        WardenDataError::NotFound(msg) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_NOT_FOUND, &msg);
        }
        WardenDataError::Unauthorized(msg) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_UNAUTHORIZED, &msg);
        }
        WardenDataError::QueueFull => {
            st.push_error_frame(
                hdr.opcode,
                hdr.stream_id,
                STATUS_INVALID_ARGUMENT,
                "queue is full",
            );
        }
        WardenDataError::MessageTooLarge { len, max } => {
            st.push_error_frame(
                hdr.opcode,
                hdr.stream_id,
                STATUS_INVALID_ARGUMENT,
                &format!("message length {len} exceeds shared-memory ring max {max}"),
            );
        }
        WardenDataError::UpstreamUnavailable(msg) => {
            let status = if msg.contains("no upstream data relay backend is configured") {
                STATUS_INVALID_ARGUMENT
            } else {
                STATUS_INTERNAL_ERROR
            };
            st.push_error_frame(hdr.opcode, hdr.stream_id, status, &msg);
        }
        WardenDataError::UpstreamOutcomeUnknown(msg) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_TIMEOUT, &msg);
        }
        WardenDataError::TimedOut => {
            st.push_error_frame(
                hdr.opcode,
                hdr.stream_id,
                STATUS_TIMEOUT,
                "worker data relay timed out",
            );
        }
        other => {
            st.push_error_frame(
                hdr.opcode,
                hdr.stream_id,
                STATUS_INTERNAL_ERROR,
                &other.to_string(),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers: canonical key, RVDT header/error encoding, zero-panic reader
// ---------------------------------------------------------------------------

/// Length-prefixed canonical key so `("a:b", "c")` (`"3:a:b:c"`) and `("a", "b:c")` (`"1:a:b:c"`)
/// can never collide.
fn canonical_object_key(namespace: &str, name: &str) -> String {
    format!("{}:{namespace}:{name}", namespace.len())
}

#[inline]
fn append_rvdt_header(
    out: &mut Vec<u8>,
    opcode: u16,
    status: u16,
    stream_id: u64,
    payload_len: u32,
) {
    out.extend_from_slice(&DATA_FRAME_MAGIC);
    out.extend_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
    out.extend_from_slice(&(FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&status.to_le_bytes());
    out.extend_from_slice(&stream_id.to_le_bytes());
    out.extend_from_slice(&payload_len.to_le_bytes());
}

fn append_error_frame(out: &mut Vec<u8>, opcode: u16, stream_id: u64, status: u16, msg: &str) {
    let msg_bytes = msg.as_bytes();
    let payload_len = (4 + msg_bytes.len()) as u32;
    append_rvdt_header(out, opcode, status, stream_id, payload_len);
    out.extend_from_slice(&(msg_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(msg_bytes);
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

struct RvdtReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> RvdtReader<'a> {
    #[inline]
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    const fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline]
    fn take(&mut self, n: usize) -> Result<&'a [u8], (u16, String)> {
        if self.remaining() < n {
            return Err((
                STATUS_INVALID_FRAME,
                format!(
                    "truncated RVDT payload: needed {n} bytes, {} remaining",
                    self.remaining()
                ),
            ));
        }
        let start = self.pos;
        self.pos += n;
        Ok(&self.buf[start..start + n])
    }

    #[inline]
    fn get_u8(&mut self) -> Result<u8, (u16, String)> {
        Ok(self.take(1)?[0])
    }

    #[inline]
    fn get_bool_u8(&mut self, field: &str) -> Result<bool, (u16, String)> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err((
                STATUS_INVALID_FRAME,
                format!("invalid boolean byte {other} for {field}"),
            )),
        }
    }

    #[inline]
    fn get_u16(&mut self) -> Result<u16, (u16, String)> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    #[inline]
    fn get_u32(&mut self) -> Result<u32, (u16, String)> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    fn get_u64(&mut self) -> Result<u64, (u16, String)> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    fn get_i64(&mut self) -> Result<i64, (u16, String)> {
        let b = self.take(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    fn get_opt_i64(&mut self) -> Result<Option<i64>, (u16, String)> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.get_i64()?)),
            other => Err((STATUS_INVALID_FRAME, format!("invalid opt_i64 tag {other}"))),
        }
    }

    #[inline]
    fn get_bytes(&mut self) -> Result<&'a [u8], (u16, String)> {
        let len = self.get_u32()? as usize;
        self.take(len)
    }

    #[inline]
    fn get_str(&mut self) -> Result<&'a str, (u16, String)> {
        let bytes = self.get_bytes()?;
        std::str::from_utf8(bytes).map_err(|_| {
            (
                STATUS_INVALID_FRAME,
                "invalid UTF-8 string in RVDT frame".into(),
            )
        })
    }

    #[inline]
    fn get_checked_count(&mut self, min_item_bytes: usize) -> Result<usize, (u16, String)> {
        let count = self.get_u32()? as usize;
        let min_total = count.checked_mul(min_item_bytes).ok_or_else(|| {
            (
                STATUS_INVALID_FRAME,
                format!("collection count {count} overflows frame bounds"),
            )
        })?;
        if min_total > self.remaining() {
            return Err((
                STATUS_INVALID_FRAME,
                format!(
                    "collection count {count} requires at least {min_total} bytes, {} remaining",
                    self.remaining()
                ),
            ));
        }
        Ok(count)
    }

    #[inline]
    fn expect_eof(&self) -> Result<(), (u16, String)> {
        if self.remaining() != 0 {
            return Err((
                STATUS_INVALID_FRAME,
                format!("{} trailing bytes in RVDT payload", self.remaining()),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod relay_outcome_tests {
    use super::*;

    #[test]
    fn the_warden_and_the_relay_agree_on_which_opcodes_are_reads() {
        for opcode in 0..=u16::MAX {
            assert_eq!(
                is_pure_read_opcode(opcode),
                rvisor_worker_data::upstream::is_pure_read_opcode(opcode),
                "opcode {opcode:#06x}"
            );
        }
    }

    #[test]
    fn object_slots_are_reserved_before_create_and_retained_for_unknown_outcomes() {
        let mut objects = ObjectRegistry::new();
        for n in 1..MAX_TRACKED_ENTRIES {
            objects
                .by_key
                .insert((LocalObjectKind::Ring, n.to_string()), n as u64);
        }
        let last = (LocalObjectKind::Queue, "last".to_owned());
        let next = (LocalObjectKind::Queue, "next".to_owned());
        assert!(objects.reserve_create(&last));
        assert!(objects.reserve_create(&last));
        objects.failed_create(&last, false);
        assert!(!objects.reserve_create(&next));
        objects.failed_create(&last, false);
        assert!(objects.reserve_create(&next));
        objects.failed_create(&next, true);
        assert!(!objects.reserve_create(&last));
        assert!(objects.reserve_create(&next));
        let spec = TrackedObjectSpec {
            kind: next.0,
            canonical_key: next.1.clone(),
            capacity: 8,
            default_visibility_ms: 1,
        };
        assert!(objects.record_object(42, spec).1);
        assert!(objects.pending.is_empty());
        assert!(objects.reserve_create(&next));
        assert!(!objects.reserve_create(&last));

        let daemon = rvisor_worker_data::WorkerDataDaemon::new(Default::default()).unwrap();
        let handle = daemon.start_in_process();
        let (warden, worker) =
            rvisor_ring::RingPair::create(rvisor_worker_data::default_data_ring_pair_config())
                .unwrap();
        handle.attach_endpoint(worker).unwrap();
        let mut client = WardenDataClient::connect_endpoint(warden, JobId::new(0, 42)).unwrap();
        let new_ring = TrackedObjectSpec {
            kind: LocalObjectKind::Ring,
            canonical_key: "new-ring".into(),
            capacity: 1,
            default_visibility_ms: 0,
        };
        let result = open_reserved_object(&RwLock::new(objects), &mut client, new_ring).unwrap();
        assert_eq!(
            handle.stats().local_rings,
            0,
            "no create was sent to the daemon"
        );
        assert!(result.is_none());
        client.close();
        handle.shutdown();
    }

    #[test]
    fn validate_upstream_reply_accepts_flag_grant_and_rejects_unknown_flags() {
        assert_eq!(KNOWN_FLAGS_MASK, 0x003F);

        let req = ParsedHeader {
            raw_hdr: [0u8; FRAME_HEADER_LEN],
            flags: FLAG_GRANT,
            opcode: OP_PING,
            stream_id: 9,
        };
        let make_reply = |flags: u16| -> Vec<u8> {
            let mut hdr = vec![0u8; FRAME_HEADER_LEN];
            hdr[0..4].copy_from_slice(&DATA_FRAME_MAGIC);
            hdr[4..6].copy_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
            hdr[6..8].copy_from_slice(&flags.to_le_bytes());
            hdr[8..10].copy_from_slice(&OP_PING.to_le_bytes());
            hdr[10..12].copy_from_slice(&STATUS_OK.to_le_bytes());
            hdr[12..20].copy_from_slice(&9u64.to_le_bytes());
            hdr
        };

        assert!(validate_upstream_reply(
            req,
            &make_reply(FLAG_RESPONSE | FLAG_STREAM_END | FLAG_GRANT)
        ));
        for unknown_bit in [0x0040u16, 0x8000u16] {
            assert!(
                !validate_upstream_reply(
                    req,
                    &make_reply(FLAG_RESPONSE | FLAG_STREAM_END | unknown_bit)
                ),
                "unknown flag bit {unknown_bit:#06x} must be rejected"
            );
        }
    }

    #[test]
    fn guest_request_with_flag_grant_is_rejected_with_invalid_frame() {
        let mut conn = RelayConn::new();
        let mut hdr = [0u8; FRAME_HEADER_LEN];
        hdr[0..4].copy_from_slice(&DATA_FRAME_MAGIC);
        hdr[4..6].copy_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
        hdr[6..8].copy_from_slice(&FLAG_GRANT.to_le_bytes());
        hdr[8..10].copy_from_slice(&OP_PING.to_le_bytes());
        hdr[12..20].copy_from_slice(&11u64.to_le_bytes());
        let shared = Arc::new(RelayShared {
            socket_path: PathBuf::from("/nonexistent/relay.sock"),
            job_id: JobId::new(0, 1),
            upstream_scope: None,
            objects: RwLock::new(ObjectRegistry::default()),
            client_pool: Mutex::new(Vec::new()),
            client_pool_cv: Condvar::new(),
            client_pool_limit: 1,
            client_pool_open: AtomicUsize::new(0),
            max_conns: 4,
            open_conns: AtomicUsize::new(1),
            detached: AtomicBool::new(false),
            detach_gen: AtomicU64::new(0),
            active_conns: Mutex::new(Vec::new()),
        });
        let (written, _) = conn.write_bytes(&shared, &hdr).unwrap();
        assert_eq!(written, FRAME_HEADER_LEN);
        let mut reply = [0u8; 256];
        let (n, _) = conn.read_bytes(&mut reply).unwrap();
        assert!(n >= FRAME_HEADER_LEN);
        let status = u16::from_le_bytes([reply[10], reply[11]]);
        assert_eq!(status, STATUS_INVALID_FRAME);
    }
}
