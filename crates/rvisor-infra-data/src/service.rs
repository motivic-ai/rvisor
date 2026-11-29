//! Core [`DataService`] engine tying together catalog, sessions, all 7 data primitives,
//! `rvisor-blob` spilling, group-commit WAL replay, regional quorum replication, and cross-region
//! CRDT sync / global home-region forwarding.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_protocol::LeaderTerm;

use crate::catalog::{
    BlobSpiller, DEFAULT_BLOB_SPILL_THRESHOLD, DEFAULT_EPHEMERAL_TTL_MS, ObjectMeta, SessionTable,
    StoredValue,
};
use crate::counter::CounterObject;
use crate::dict::DictObject;
use crate::error::DataError;
use crate::future::FutureObject;
use crate::lock::LockObject;
use crate::log::{DataLog, LocalWalDataLog};
use crate::proto::{
    BinReader, BinWriter, Consistency, CounterDeltaSlot, CreateOrOpenReq, CreateOrOpenResp,
    DATA_PROTO_VERSION, DictDeltaEntry, DictTxWrite, FLAG_DURABLE, FLAG_STALE_OK, LockMode,
    MAX_DATA_FRAME_LEN, OBJ_FLAG_SINGLE_READER, ObjectKind, Opcode, negotiate_data_version,
};
use crate::queue::QueueObject;
use crate::replication::{QuorumReplicator, RemoteRegionPool};
use crate::ring::RingObject;
use crate::util::{
    Clock, FastBuildHasher, SystemClock, generate_capability_token, generate_server_id,
};

// WAL command record discriminants
const WAL_CMD_CREATE_OBJECT: u8 = 1;
const WAL_CMD_DELETE_OBJECT: u8 = 2;
const WAL_CMD_RING_APPEND: u8 = 3;
const WAL_CMD_QUEUE_PUT: u8 = 4;
const WAL_CMD_QUEUE_ACK_SEQS: u8 = 5;
const WAL_CMD_DICT_PUT: u8 = 6;
const WAL_CMD_DICT_DELETE: u8 = 7;
const WAL_CMD_DICT_CLEAR: u8 = 8;
const WAL_CMD_DICT_MERGE_DELTA: u8 = 9;
const WAL_CMD_DICT_TX: u8 = 10;
const WAL_CMD_COUNTER_SET: u8 = 11;
const WAL_CMD_COUNTER_ADD: u8 = 12;
const WAL_CMD_COUNTER_MERGE_DELTA: u8 = 13;
const WAL_CMD_LOCK_GRANT: u8 = 14;
const WAL_CMD_LOCK_RENEW: u8 = 15;
const WAL_CMD_LOCK_RELEASE: u8 = 16;
const WAL_CMD_FUTURE_RESOLVE: u8 = 17;
const WAL_CMD_FUTURE_SUBSCRIBE: u8 = 18;
const WAL_CMD_FUTURE_ACK: u8 = 19;

/// Configuration for [`DataService`].
#[derive(Clone, Debug)]
pub struct DataServiceConfig {
    pub region_name: String,
    pub region_id: u32,
    pub server_id: u64,
    pub blob_spill_threshold: usize,
    pub quorum_timeout: Duration,
    pub peers: Vec<String>,
    pub remote_regions: HashMap<String, String>,
}

impl Default for DataServiceConfig {
    fn default() -> Self {
        Self {
            region_name: "local".into(),
            region_id: 1,
            server_id: generate_server_id(),
            blob_spill_threshold: DEFAULT_BLOB_SPILL_THRESHOLD,
            quorum_timeout: Duration::from_secs(3),
            peers: Vec::new(),
            remote_regions: HashMap::new(),
        }
    }
}

enum PrimitiveBody {
    Ring(RingObject),
    Queue(QueueObject),
    Dict(DictObject),
    Counter(CounterObject),
    Lock(LockObject),
    Future(FutureObject),
}

struct ObjectEntry {
    meta: ObjectMeta,
    create_params: CreateOrOpenReq,
    logged_in_wal: AtomicBool,
    body: PrimitiveBody,
}

impl ObjectEntry {
    fn close_and_wake(&self) {
        match &self.body {
            PrimitiveBody::Ring(r) => r.close_and_wake(),
            PrimitiveBody::Queue(q) => q.close_and_wake(),
            PrimitiveBody::Lock(l) => l.close_and_wake(),
            PrimitiveBody::Future(f) => f.close_and_wake(),
            PrimitiveBody::Dict(_) | PrimitiveBody::Counter(_) => {}
        }
    }

    fn wake_waiters(&self) {
        match &self.body {
            PrimitiveBody::Ring(r) => r.wake_waiters(),
            PrimitiveBody::Queue(q) => q.wake_waiters(),
            PrimitiveBody::Lock(l) => l.wake_waiters(),
            PrimitiveBody::Future(f) => f.wake_waiters(),
            PrimitiveBody::Dict(_) | PrimitiveBody::Counter(_) => {}
        }
    }

    fn is_remote_global(&self, local_region: &str) -> bool {
        self.meta.consistency == Consistency::Global
            && !self.meta.home_region.is_empty()
            && self.meta.home_region != local_region
            && self.meta.remote_object_id.is_some()
    }
}

struct CatalogState {
    next_object_id: u64,
    by_id: HashMap<u64, Arc<ObjectEntry>, FastBuildHasher>,
    by_name: HashMap<(String, String), u64, FastBuildHasher>,
}

/// Core multi-primitive data service.
pub struct DataService {
    cfg: DataServiceConfig,
    log: Arc<dyn DataLog>,
    spiller: BlobSpiller,
    clock: Arc<dyn Clock>,
    catalog: RwLock<CatalogState>,
    sessions: Mutex<SessionTable>,
    replicator: Option<QuorumReplicator>,
    remote_regions: RemoteRegionPool,
    /// Follower-side applied log index for `ReplicateLogBatch`.
    applied_index: Mutex<u64>,
    /// Active in-flight cancellable streams: `stream_id -> cancel flag`.
    inflight_streams: Mutex<HashMap<u64, Arc<AtomicBool>, FastBuildHasher>>,
    shutdown: AtomicBool,
}

impl DataService {
    /// Open or initialize a [`DataService`], replaying all committed records from `log`.
    pub fn open(
        cfg: DataServiceConfig,
        log: Arc<dyn DataLog>,
        blob_store: Arc<dyn BlobStore>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DataError> {
        let spiller = BlobSpiller::new(blob_store, cfg.blob_spill_threshold);
        let replicator = if cfg.peers.is_empty() {
            None
        } else {
            Some(QuorumReplicator::start(cfg.peers.clone(), Arc::clone(&log)))
        };
        let remote_regions = RemoteRegionPool::new(cfg.remote_regions.clone());

        let svc = Self {
            cfg,
            log,
            spiller,
            clock,
            catalog: RwLock::new(CatalogState {
                next_object_id: 1,
                by_id: HashMap::with_hasher(FastBuildHasher::new()),
                by_name: HashMap::with_hasher(FastBuildHasher::new()),
            }),
            sessions: Mutex::new(SessionTable::new()),
            replicator,
            remote_regions,
            applied_index: Mutex::new(0),
            inflight_streams: Mutex::new(HashMap::with_hasher(FastBuildHasher::new())),
            shutdown: AtomicBool::new(false),
        };

        // Replay durable WAL history to recover persisted objects and state.
        let entries = svc.log.replay_from(1)?;
        let mut max_applied = 0u64;
        for entry in entries {
            svc.apply_wal_command(&entry.payload)?;
            max_applied = max_applied.max(entry.index);
        }
        *svc.applied_index.lock().unwrap_or_else(|e| e.into_inner()) = max_applied;

        Ok(svc)
    }

    /// Construct an in-memory single-node [`DataService`] (convenient for unit tests).
    pub fn in_memory() -> Self {
        Self::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("in-memory DataService init cannot fail")
    }

    pub fn config(&self) -> &DataServiceConfig {
        &self.cfg
    }

    pub fn log(&self) -> &Arc<dyn DataLog> {
        &self.log
    }

    pub fn spiller(&self) -> &BlobSpiller {
        &self.spiller
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    pub fn has_remote_regions(&self) -> bool {
        !self.remote_regions.is_empty()
    }

    /// Signal graceful shutdown and wake all blocked long-poll waiters.
    pub fn signal_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(ref repl) = self.replicator {
            repl.shutdown();
        }
        let entries: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id.values().cloned().collect()
        };
        for e in entries {
            e.close_and_wake();
        }
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }

    /// Periodic maintenance tick: expire sessions + ephemeral objects, queue visibility timeouts,
    /// and lock TTL leases.
    pub fn tick_reaper(&self) {
        let now_ms = self.clock.now_ms();

        // 1. Reap expired sessions and their ephemeral objects.
        let expired_from_sessions = {
            let mut sess = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sess.reap_expired(now_ms)
        };
        if !expired_from_sessions.is_empty() {
            let mut removed = Vec::new();
            {
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                for oid in expired_from_sessions {
                    if let Some(entry) = cat.by_id.remove(&oid) {
                        if !entry.meta.ephemeral {
                            cat.by_name
                                .remove(&(entry.meta.namespace.clone(), entry.meta.name.clone()));
                        }
                        removed.push(entry);
                    }
                }
            }
            for e in removed {
                e.close_and_wake();
            }
        }

        // 2. Snapshot current entries without holding catalog lock while ticking individual objects.
        let snapshot: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id.values().cloned().collect()
        };

        let mut expired_standalone = Vec::new();
        for entry in snapshot {
            if let Some(exp) = entry.meta.standalone_expires_at_ms
                && exp <= now_ms
            {
                expired_standalone.push(entry.meta.object_id);
                continue;
            }
            match &entry.body {
                PrimitiveBody::Queue(q) => {
                    q.tick(now_ms);
                }
                PrimitiveBody::Lock(l) => {
                    l.tick(now_ms);
                }
                _ => {}
            }
        }

        if !expired_standalone.is_empty() {
            let mut removed = Vec::new();
            {
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                for oid in expired_standalone {
                    if let Some(entry) = cat.by_id.remove(&oid) {
                        removed.push(entry);
                    }
                }
            }
            for e in removed {
                e.close_and_wake();
            }
        }
    }

    /// Push dirty regional CRDT deltas (`Dict` LWW-Element-Map and `Counter` PN-Counter) to all
    /// configured remote regional leaders.
    pub fn sync_cross_region_once(&self) -> usize {
        if self.remote_regions.is_empty() {
            return 0;
        }
        let peers = self.remote_regions.region_names();
        let snapshot: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id
                .values()
                .filter(|e| {
                    !e.meta.ephemeral
                        && e.meta.consistency == Consistency::Regional
                        && matches!(e.body, PrimitiveBody::Dict(_) | PrimitiveBody::Counter(_))
                })
                .cloned()
                .collect()
        };

        let mut synced_ops = 0usize;
        for entry in snapshot {
            match &entry.body {
                PrimitiveBody::Dict(dict) if dict.has_dirty_deltas() => {
                    if let Ok(deltas) = dict.export_deltas(false, false, &self.spiller)
                        && !deltas.is_empty()
                    {
                        let mut all_ok = true;
                        for region in &peers {
                            if self
                                .remote_regions
                                .send_dict_delta(
                                    region,
                                    &entry.meta.namespace,
                                    &entry.meta.name,
                                    self.cfg.region_id,
                                    &deltas,
                                )
                                .is_ok()
                            {
                                synced_ops += 1;
                            } else {
                                all_ok = false;
                            }
                        }
                        if all_ok {
                            let _ = dict.export_deltas(false, true, &self.spiller);
                        }
                    }
                }
                PrimitiveBody::Counter(counter) if counter.is_dirty() => {
                    let slots = counter.export_delta(false);
                    if !slots.is_empty() {
                        let mut all_ok = true;
                        for region in &peers {
                            if self
                                .remote_regions
                                .send_counter_delta(
                                    region,
                                    &entry.meta.namespace,
                                    &entry.meta.name,
                                    self.cfg.region_id,
                                    &slots,
                                )
                                .is_ok()
                            {
                                synced_ops += 1;
                            } else {
                                all_ok = false;
                            }
                        }
                        if all_ok {
                            let _ = counter.export_delta(true);
                        }
                    }
                }
                _ => {}
            }
        }
        synced_ops
    }

    fn inline_wal_values(&self) -> bool {
        self.replicator.is_some()
    }

    fn commit_wal_bytes(&self, wal_payload: &[u8]) -> Result<u64, DataError> {
        let idx = self.log.append(wal_payload)?;
        if let Some(ref repl) = self.replicator {
            repl.replicate_and_wait(idx, self.cfg.quorum_timeout)?;
        }
        Ok(idx)
    }

    fn ensure_object_logged(&self, entry: &ObjectEntry) -> Result<(), DataError> {
        if !entry.logged_in_wal.swap(true, Ordering::AcqRel) {
            let (read_token, write_token) = match &entry.body {
                PrimitiveBody::Future(f) => f.tokens(),
                _ => (0, 0),
            };
            let mut w = BinWriter::with_capacity(128);
            encode_wal_create_object(
                &mut w,
                entry.meta.object_id,
                &entry.create_params,
                read_token,
                write_token,
            );
            if let Err(err) = self.commit_wal_bytes(w.as_slice()) {
                entry.logged_in_wal.store(false, Ordering::Release);
                return Err(err);
            }
        }
        Ok(())
    }

    fn lookup_object(&self, object_id: u64) -> Result<Arc<ObjectEntry>, DataError> {
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        cat.by_id
            .get(&object_id)
            .cloned()
            .ok_or_else(|| DataError::NotFound(format!("object {object_id} not found")))
    }

    fn lookup_object_kind(
        &self,
        object_id: u64,
        expected: ObjectKind,
    ) -> Result<Arc<ObjectEntry>, DataError> {
        let entry = self.lookup_object(object_id)?;
        if entry.meta.kind != expected {
            return Err(DataError::KindMismatch(format!(
                "object {object_id} is {:?}, expected {expected:?}",
                entry.meta.kind
            )));
        }
        Ok(entry)
    }

    fn lookup_lock_object(&self, object_id: u64) -> Result<Arc<ObjectEntry>, DataError> {
        let entry = self.lookup_object(object_id)?;
        if !entry.meta.kind.is_lock() {
            return Err(DataError::KindMismatch(format!(
                "object {object_id} is {:?}, expected Lock/RLock/RWLock",
                entry.meta.kind
            )));
        }
        Ok(entry)
    }

    /// Register a cancellable stream guard for long-poll operations.
    fn register_stream_cancel(&self, stream_id: u64) -> Option<StreamCancelGuard<'_>> {
        if stream_id == 0 {
            return None;
        }
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut map = self
                .inflight_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.insert(stream_id, Arc::clone(&flag));
        }
        Some(StreamCancelGuard {
            svc: self,
            stream_id,
            flag,
        })
    }

    /// Cancel an in-flight `stream_id`, waking blocked waiters promptly.
    pub fn cancel_stream(&self, target_stream_id: u64) -> bool {
        let found = {
            let map = self
                .inflight_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(flag) = map.get(&target_stream_id) {
                flag.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        if found {
            let entries: Vec<Arc<ObjectEntry>> = {
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.by_id.values().cloned().collect()
            };
            for e in entries {
                e.wake_waiters();
            }
        }
        found
    }

    /// Primary wire request dispatcher. Takes ownership of `req_payload` so zero-copy batch opcodes
    /// (`RingAppend` / `QueuePut`) can wrap the frame buffer directly in an `Arc<Vec<u8>>` without
    /// copying per-message payloads!
    ///
    /// Returns the unused/reusable `req_payload` buffer back to the connection loop alongside `Ok`
    /// or `Err` so steady-state RPCs reuse memory without allocator churn.
    pub fn dispatch_frame(
        &self,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        req_payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        out.clear();
        if self.shutdown.load(Ordering::Relaxed) && opcode != Opcode::Ping {
            return (
                Err(DataError::Draining("server is shutting down".into())),
                req_payload,
            );
        }

        let durable_flag = (flags & FLAG_DURABLE) != 0;
        let stale_ok = (flags & FLAG_STALE_OK) != 0;

        // Zero-copy fast path for RingAppend and QueuePut (transfers `req_payload` into Arc).
        match opcode {
            Opcode::RingAppend => {
                let res = self.handle_ring_append_owned(flags, durable_flag, req_payload, out);
                return (res, Vec::new());
            }
            Opcode::QueuePut => {
                let res = self.handle_queue_put_owned(flags, durable_flag, req_payload, out);
                return (res, Vec::new());
            }
            _ => {}
        }

        let res = match opcode {
            Opcode::Hello => self.handle_hello(&req_payload, out),
            Opcode::Ping => self.handle_ping(&req_payload, out),
            Opcode::OpenSession => self.handle_open_session(&req_payload, out),
            Opcode::HeartbeatSession => self.handle_heartbeat_session(&req_payload, out),
            Opcode::CloseSession => self.handle_close_session(&req_payload, out),
            Opcode::CreateOrOpenObject => self.handle_create_or_open(&req_payload, out),
            Opcode::DeleteObject => self.handle_delete_object(&req_payload, out),
            Opcode::ListObjects => self.handle_list_objects(&req_payload, out),
            Opcode::CancelStream => self.handle_cancel_stream(&req_payload, out),

            Opcode::RingFetch => self.handle_ring_fetch(flags, stream_id, &req_payload, out),
            Opcode::RingSeek => self.handle_ring_seek(flags, &req_payload, out),
            Opcode::RingStats => self.handle_ring_stats(flags, &req_payload, out),

            Opcode::QueueGet => {
                self.handle_queue_get(flags, durable_flag, stream_id, &req_payload, out)
            }
            Opcode::QueueAck => self.handle_queue_ack(flags, durable_flag, &req_payload, out),
            Opcode::QueueNack => self.handle_queue_nack(flags, &req_payload, out),
            Opcode::QueueStats => self.handle_queue_stats(flags, &req_payload, out),

            Opcode::DictGet => self.handle_dict_get(flags, stale_ok, &req_payload, out),
            Opcode::DictPut => self.handle_dict_put(flags, durable_flag, &req_payload, out),
            Opcode::DictDelete => self.handle_dict_delete(flags, durable_flag, &req_payload, out),
            Opcode::DictCas => self.handle_dict_cas(flags, durable_flag, &req_payload, out),
            Opcode::DictKeys => self.handle_dict_keys(flags, stale_ok, &req_payload, out),
            Opcode::DictTx => self.handle_dict_tx(flags, durable_flag, &req_payload, out),
            Opcode::DictLen => self.handle_dict_len(flags, stale_ok, &req_payload, out),
            Opcode::DictClear => self.handle_dict_clear(flags, durable_flag, &req_payload, out),

            Opcode::CounterAdd => self.handle_counter_add(flags, durable_flag, &req_payload, out),
            Opcode::CounterGet => self.handle_counter_get(flags, stale_ok, &req_payload, out),
            Opcode::CounterSet => self.handle_counter_set(flags, durable_flag, &req_payload, out),
            Opcode::CounterCas => self.handle_counter_cas(flags, durable_flag, &req_payload, out),

            Opcode::LockAcquire => self.handle_lock_acquire(flags, stream_id, &req_payload, out),
            Opcode::LockRelease => self.handle_lock_release(flags, &req_payload, out),
            Opcode::LockRenew => self.handle_lock_renew(flags, &req_payload, out),
            Opcode::LockCheck => self.handle_lock_check(flags, &req_payload, out),

            Opcode::FutureResolve => self.handle_future_resolve(flags, &req_payload, out),
            Opcode::FutureAwait => self.handle_future_await(flags, stream_id, &req_payload, out),
            Opcode::FutureSubscribe => {
                self.handle_future_subscribe(flags, stream_id, &req_payload, out)
            }
            Opcode::FutureAckNotification => {
                self.handle_future_ack_notification(flags, &req_payload, out)
            }

            Opcode::SyncDictDelta => self.handle_sync_dict_delta(&req_payload, out),
            Opcode::SyncCounterDelta => self.handle_sync_counter_delta(&req_payload, out),
            Opcode::ReplicateLogBatch => self.handle_replicate_log_batch(&req_payload, out),

            Opcode::RingAppend | Opcode::QueuePut => unreachable!(),
        };

        (res, req_payload)
    }

    // -----------------------------------------------------------------------
    // Forwarding helper for Global objects whose home_region != local region
    // -----------------------------------------------------------------------

    fn forward_object_op(
        &self,
        entry: &ObjectEntry,
        opcode: Opcode,
        flags: u16,
        req_payload: &[u8],
    ) -> Result<Vec<u8>, DataError> {
        let remote_id = entry.meta.remote_object_id.ok_or_else(|| {
            DataError::InternalError("missing remote_object_id for global proxy".into())
        })?;
        if req_payload.len() < 8 {
            return Err(DataError::InvalidFrame(
                "payload shorter than object_id".into(),
            ));
        }
        let mut rewritten = req_payload.to_vec();
        rewritten[0..8].copy_from_slice(&remote_id.to_le_bytes());
        let (_hdr, resp) =
            self.remote_regions
                .forward_raw(&entry.meta.home_region, opcode, flags, &rewritten)?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Control / Session / Catalog (0x00xx)
    // -----------------------------------------------------------------------

    fn handle_hello(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let min_ver = r.read_u16()?;
        let max_ver = r.read_u16()?;
        let _client_name = r.read_str_slice()?;
        r.finish()?;

        let negotiated = negotiate_data_version(min_ver, max_ver).ok_or_else(|| {
            DataError::InvalidFrame(format!(
                "incompatible RVDT protocol version range [{min_ver}..={max_ver}] (server supports {DATA_PROTO_VERSION})"
            ))
        })?;
        out.write_u16(negotiated);
        out.write_u32(self.cfg.region_id);
        out.write_str(&self.cfg.region_name);
        out.write_u64(self.cfg.server_id);
        out.write_u32(MAX_DATA_FRAME_LEN);
        Ok(())
    }

    fn handle_ping(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let nonce = r.read_u64()?;
        r.finish()?;
        out.write_u64(nonce);
        out.write_u64(self.clock.now_ms());
        Ok(())
    }

    fn handle_open_session(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let ttl_ms = r.read_u64()?;
        let label = r.read_string()?;
        r.finish()?;
        let now_ms = self.clock.now_ms();
        let (sid, exp) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .open(ttl_ms, label, now_ms);
        out.write_u64(sid);
        out.write_u64(exp);
        Ok(())
    }

    fn handle_heartbeat_session(
        &self,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let session_id = r.read_u64()?;
        let ttl_ms = r.read_u64()?;
        r.finish()?;
        let now_ms = self.clock.now_ms();
        let exp = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .heartbeat(session_id, ttl_ms, now_ms)?;
        out.write_u64(exp);
        Ok(())
    }

    fn handle_close_session(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let session_id = r.read_u64()?;
        r.finish()?;
        let ephemeral_oids = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close(session_id);

        let mut removed = Vec::with_capacity(ephemeral_oids.len());
        {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            for oid in ephemeral_oids {
                if let Some(entry) = cat.by_id.remove(&oid) {
                    removed.push(entry);
                }
            }
        }
        let reaped = removed.len() as u32;
        for e in removed {
            e.close_and_wake();
        }
        out.write_u32(reaped);
        Ok(())
    }

    fn handle_create_or_open(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let req = CreateOrOpenReq::decode(&mut r)?;
        r.finish()?;
        let resp = self.create_or_open_internal(req)?;
        resp.encode(out);
        Ok(())
    }

    pub fn create_or_open_internal(
        &self,
        mut req: CreateOrOpenReq,
    ) -> Result<CreateOrOpenResp, DataError> {
        let now_ms = self.clock.now_ms();
        if let (Some(lo), Some(hi)) = (req.min_val, req.max_val)
            && lo > hi
        {
            return Err(DataError::InvalidArgument(format!(
                "min_val ({lo}) cannot exceed max_val ({hi})"
            )));
        }

        let ephemeral = req.name.is_empty();
        if req.home_region.is_empty() {
            req.home_region = self.cfg.region_name.clone();
        }

        // Fast check for existing named object.
        if !ephemeral {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&existing_id) = cat.by_name.get(&(req.namespace.clone(), req.name.clone()))
                && let Some(entry) = cat.by_id.get(&existing_id)
            {
                if entry.meta.kind != req.kind {
                    return Err(DataError::KindMismatch(format!(
                        "object '{}/{}' already exists with kind {:?}, requested {:?}",
                        req.namespace, req.name, entry.meta.kind, req.kind
                    )));
                }
                let (read_token, write_token) = match &entry.body {
                    PrimitiveBody::Future(f) => f.tokens(),
                    _ => (0, 0),
                };
                return Ok(CreateOrOpenResp {
                    object_id: entry.meta.object_id,
                    created: false,
                    kind: entry.meta.kind,
                    consistency: entry.meta.consistency,
                    read_token,
                    write_token,
                });
            }
        }

        // If this is a Global object homed in a remote region, forward CreateOrOpen to home first!
        let is_remote_global =
            req.consistency == Consistency::Global && req.home_region != self.cfg.region_name;
        let (remote_object_id, remote_tokens) = if is_remote_global {
            if !self.remote_regions.has_region(&req.home_region) {
                return Err(DataError::InvalidArgument(format!(
                    "home_region '{}' is not configured on region '{}'",
                    req.home_region, self.cfg.region_name
                )));
            }
            let mut fw = BinWriter::with_capacity(128);
            req.encode(&mut fw);
            let (_hdr, resp_bytes) = self.remote_regions.forward_raw(
                &req.home_region,
                Opcode::CreateOrOpenObject,
                0,
                fw.as_slice(),
            )?;
            let mut rr = BinReader::new(&resp_bytes);
            let remote_resp = CreateOrOpenResp::decode(&mut rr)?;
            rr.finish()?;
            (
                Some(remote_resp.object_id),
                Some((remote_resp.read_token, remote_resp.write_token)),
            )
        } else {
            (None, None)
        };

        // Generate capability tokens for Futures (distinct non-zero 128-bit values).
        let (read_token, write_token) = if let Some(toks) = remote_tokens {
            toks
        } else if req.kind == ObjectKind::Future {
            let rt = generate_capability_token();
            let mut wt = generate_capability_token();
            while wt == rt {
                wt = generate_capability_token();
            }
            (rt, wt)
        } else {
            (0, 0)
        };

        let body = build_primitive_body(&req, self.cfg.region_id, read_token, write_token)?;

        // Insert into catalog under write lock (re-checking named race).
        let (entry, created) = {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            if !ephemeral
                && let Some(&existing_id) =
                    cat.by_name.get(&(req.namespace.clone(), req.name.clone()))
                && let Some(existing) = cat.by_id.get(&existing_id)
            {
                if existing.meta.kind != req.kind {
                    return Err(DataError::KindMismatch(format!(
                        "object '{}/{}' already exists with kind {:?}, requested {:?}",
                        req.namespace, req.name, existing.meta.kind, req.kind
                    )));
                }
                let (rt, wt) = match &existing.body {
                    PrimitiveBody::Future(f) => f.tokens(),
                    _ => (0, 0),
                };
                return Ok(CreateOrOpenResp {
                    object_id: existing.meta.object_id,
                    created: false,
                    kind: existing.meta.kind,
                    consistency: existing.meta.consistency,
                    read_token: rt,
                    write_token: wt,
                });
            }

            let object_id = cat.next_object_id;
            if ephemeral && req.session_id != 0 {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .attach_ephemeral(req.session_id, object_id, now_ms)?;
            }
            cat.next_object_id += 1;

            let standalone_expires_at_ms = if ephemeral && req.session_id == 0 {
                let ttl = if req.ttl_ms == 0 {
                    DEFAULT_EPHEMERAL_TTL_MS
                } else {
                    req.ttl_ms
                };
                Some(now_ms.saturating_add(ttl))
            } else {
                None
            };

            let meta = ObjectMeta {
                object_id,
                kind: req.kind,
                namespace: req.namespace.clone(),
                name: req.name.clone(),
                ephemeral,
                session_id: if ephemeral { req.session_id } else { 0 },
                standalone_expires_at_ms,
                consistency: req.consistency,
                durable_default: req.durable_default || req.kind.always_durable(),
                home_region: req.home_region.clone(),
                remote_object_id,
            };

            let entry = Arc::new(ObjectEntry {
                meta,
                create_params: req.clone(),
                logged_in_wal: AtomicBool::new(false),
                body,
            });
            cat.by_id.insert(object_id, Arc::clone(&entry));
            if !ephemeral {
                cat.by_name
                    .insert((req.namespace.clone(), req.name.clone()), object_id);
            }
            (entry, true)
        };

        // Persist named or always-durable objects to WAL + quorum immediately.
        if created && (!entry.meta.ephemeral || entry.meta.durable_default) && !is_remote_global {
            self.ensure_object_logged(&entry)?;
        }

        Ok(CreateOrOpenResp {
            object_id: entry.meta.object_id,
            created,
            kind: entry.meta.kind,
            consistency: entry.meta.consistency,
            read_token,
            write_token,
        })
    }

    fn handle_delete_object(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let removed = {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cat.by_id.remove(&object_id) {
                if !entry.meta.ephemeral {
                    cat.by_name
                        .remove(&(entry.meta.namespace.clone(), entry.meta.name.clone()));
                } else if entry.meta.session_id != 0 {
                    self.sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_ephemeral(entry.meta.session_id, object_id);
                }
                Some(entry)
            } else {
                None
            }
        };

        if let Some(entry) = removed {
            entry.close_and_wake();
            if entry.is_remote_global(&self.cfg.region_name) {
                let _ = self.forward_object_op(&entry, Opcode::DeleteObject, 0, payload);
            } else if entry.logged_in_wal.load(Ordering::Acquire) {
                let mut w = BinWriter::with_capacity(16);
                w.write_u8(WAL_CMD_DELETE_OBJECT);
                w.write_u64(object_id);
                self.commit_wal_bytes(w.as_slice())?;
            }
            out.write_u8(1);
        } else {
            out.write_u8(0);
        }
        Ok(())
    }

    fn handle_list_objects(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let namespace = r.read_str_slice()?;
        let kind_filter = r.read_u8()?;
        r.finish()?;

        let filter_kind = if kind_filter == 0 {
            None
        } else {
            Some(ObjectKind::from_u8(kind_filter).ok_or_else(|| {
                DataError::InvalidArgument(format!("invalid kind_filter {kind_filter}"))
            })?)
        };

        let mut items: Vec<ObjectMeta> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id
                .values()
                .filter(|e| {
                    (namespace.is_empty() || e.meta.namespace == namespace)
                        && filter_kind.is_none_or(|k| e.meta.kind == k)
                })
                .map(|e| e.meta.clone())
                .collect()
        };
        items.sort_unstable_by_key(|m| m.object_id);

        out.write_u32(items.len() as u32);
        for m in items {
            out.write_u64(m.object_id);
            out.write_u8(m.kind as u8);
            out.write_u8(u8::from(m.ephemeral));
            out.write_u8(m.consistency as u8);
            out.write_str(&m.namespace);
            out.write_str(&m.name);
        }
        Ok(())
    }

    fn handle_cancel_stream(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let target_stream_id = r.read_u64()?;
        r.finish()?;
        let cancelled = self.cancel_stream(target_stream_id);
        out.write_u8(u8::from(cancelled));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Ring (0x01xx)
    // -----------------------------------------------------------------------

    fn handle_ring_append_owned(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let (object_id, spans) = {
            let mut r = BinReader::new(&payload);
            let oid = r.read_u64()?;
            let count = r.read_checked_count(4)?;
            let mut spans = Vec::with_capacity(count);
            for _ in 0..count {
                spans.push(r.read_bytes_span()?);
            }
            r.finish()?;
            (oid, spans)
        };

        let entry = self.lookup_object_kind(object_id, ObjectKind::Ring)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::RingAppend, flags, &payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let shared_buf = Arc::new(payload);
        let mut stored = Vec::with_capacity(spans.len());
        for (start, len) in spans {
            stored.push(self.spiller.store_shared(&shared_buf, start, len)?);
        }

        let durable = durable_flag || entry.meta.durable_default;
        if durable && !stored.is_empty() {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(64 + stored.len() * 32);
            w.write_u8(WAL_CMD_RING_APPEND);
            w.write_u64(object_id);
            w.write_u32(stored.len() as u32);
            let inline = self.inline_wal_values();
            for v in &stored {
                self.spiller.encode_wal_value(v, inline, &mut w)?;
            }
            self.commit_wal_bytes(w.as_slice())?;
        }

        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        let resp = ring.append_batch(stored);
        out.write_u64(resp.first_seq);
        out.write_u64(resp.last_seq);
        out.write_u64(resp.tail_seq);
        Ok(())
    }

    fn handle_ring_fetch(
        &self,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let reader_id = r.read_str_slice()?;
        let from_seq = r.read_u64()?;
        let max_items = r.read_u32()?;
        let max_bytes = r.read_u32()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Ring)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::RingFetch, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        ring.fetch_into_writer(
            reader_id,
            from_seq,
            max_items,
            max_bytes,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            cancel_ref,
            out,
        )
    }

    fn handle_ring_seek(
        &self,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let reader_id = r.read_str_slice()?;
        let target_seq = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Ring)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::RingSeek, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        let resp = ring.seek(reader_id, target_seq)?;
        out.write_u64(resp.new_cursor);
        out.write_u64(resp.earliest_seq);
        out.write_u64(resp.tail_seq);
        Ok(())
    }

    fn handle_ring_stats(
        &self,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Ring)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::RingStats, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        let resp = ring.stats();
        out.write_u64(resp.earliest_seq);
        out.write_u64(resp.tail_seq);
        out.write_u64(resp.len);
        out.write_u64(resp.total_bytes);
        out.write_u64(resp.capacity);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Queue (0x02xx)
    // -----------------------------------------------------------------------

    fn handle_queue_put_owned(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let (object_id, spans) = {
            let mut r = BinReader::new(&payload);
            let oid = r.read_u64()?;
            let count = r.read_checked_count(4)?;
            let mut spans = Vec::with_capacity(count);
            for _ in 0..count {
                spans.push(r.read_bytes_span()?);
            }
            r.finish()?;
            (oid, spans)
        };

        let entry = self.lookup_object_kind(object_id, ObjectKind::Queue)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueuePut, flags, &payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let shared_buf = Arc::new(payload);
        let mut stored = Vec::with_capacity(spans.len());
        for (start, len) in spans {
            stored.push(self.spiller.store_shared(&shared_buf, start, len)?);
        }

        let durable = durable_flag || entry.meta.durable_default;
        if durable && !stored.is_empty() {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(64 + stored.len() * 32);
            w.write_u8(WAL_CMD_QUEUE_PUT);
            w.write_u64(object_id);
            w.write_u32(stored.len() as u32);
            let inline = self.inline_wal_values();
            for v in &stored {
                self.spiller.encode_wal_value(v, inline, &mut w)?;
            }
            self.commit_wal_bytes(w.as_slice())?;
        }

        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let resp = queue.put_batch(stored);
        out.write_u64(resp.first_seq);
        out.write_u64(resp.last_seq);
        out.write_u64(resp.backlog);
        Ok(())
    }

    fn handle_queue_get(
        &self,
        flags: u16,
        durable_flag: bool,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let consumer_id = r.read_str_slice()?;
        let max_items = r.read_u32()?;
        let wait_ms = r.read_u32()?;
        let visibility_timeout_ms = r.read_u64()?;
        let auto_ack = r.read_bool_u8("auto_ack")?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Queue)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueueGet, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let delivered_seqs = queue.get_into_writer(
            consumer_id,
            max_items,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            self.clock.as_ref(),
            &self.spiller,
            &self.shutdown,
            cancel_ref,
            out,
        )?;

        let fast_acked = (entry.create_params.obj_flags & OBJ_FLAG_SINGLE_READER) != 0 || auto_ack;
        if fast_acked && !delivered_seqs.is_empty() && (durable_flag || entry.meta.durable_default)
        {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(16 + delivered_seqs.len() * 8);
            w.write_u8(WAL_CMD_QUEUE_ACK_SEQS);
            w.write_u64(object_id);
            w.write_u32(delivered_seqs.len() as u32);
            for s in delivered_seqs {
                w.write_u64(s);
            }
            self.commit_wal_bytes(w.as_slice())?;
        }
        Ok(())
    }

    fn handle_queue_ack(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(8)?;
        let mut dids = Vec::with_capacity(count);
        for _ in 0..count {
            dids.push(r.read_u64()?);
        }
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Queue)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueueAck, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let (acked, acked_seqs) = queue.ack(&dids);
        if !acked_seqs.is_empty() && (durable_flag || entry.meta.durable_default) {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(16 + acked_seqs.len() * 8);
            w.write_u8(WAL_CMD_QUEUE_ACK_SEQS);
            w.write_u64(object_id);
            w.write_u32(acked_seqs.len() as u32);
            for s in acked_seqs {
                w.write_u64(s);
            }
            self.commit_wal_bytes(w.as_slice())?;
        }
        out.write_u32(acked);
        Ok(())
    }

    fn handle_queue_nack(
        &self,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(8)?;
        let mut dids = Vec::with_capacity(count);
        for _ in 0..count {
            dids.push(r.read_u64()?);
        }
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Queue)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueueNack, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let requeued = queue.nack(&dids);
        out.write_u32(requeued);
        Ok(())
    }

    fn handle_queue_stats(
        &self,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Queue)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueueStats, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let st = queue.stats(self.clock.now_ms());
        out.write_u64(st.queued);
        out.write_u64(st.in_flight);
        out.write_u64(st.total_enqueued);
        out.write_u64(st.total_acked);
        out.write_u64(st.total_redelivered);
        out.write_u8(u8::from(st.single_reader));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Dict (0x03xx)
    // -----------------------------------------------------------------------

    fn handle_dict_get(
        &self,
        flags: u16,
        stale_ok: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(4)?;
        let mut keys = Vec::with_capacity(count);
        for _ in 0..count {
            keys.push(r.read_bytes_slice()?);
        }
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Dict)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(&entry, Opcode::DictGet, flags, payload)?;
            // Refresh local cache from authoritative home-leader response.
            let mut rr = BinReader::new(&resp);
            if let Ok(rcount) = rr.read_checked_count(1)
                && rcount == keys.len()
            {
                for &k in &keys {
                    if let Ok(present) = rr.read_u8() {
                        if present == 1
                            && let (Ok(ver), Ok(val)) = (rr.read_u64(), rr.read_bytes_slice())
                            && let Ok(sv) = self.spiller.store_slice(val)
                        {
                            dict.apply_cache_put(k.to_vec(), sv, ver);
                        } else if present == 0 {
                            dict.apply_cache_delete(k);
                        }
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        dict.get_batch_into_writer(&keys, &self.spiller, out)
    }

    fn handle_dict_put(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(8)?;
        let mut pairs = Vec::with_capacity(count);
        for _ in 0..count {
            let k = r.read_bytes_vec()?;
            let v = r.read_bytes_slice()?;
            pairs.push((k, self.spiller.store_slice(v)?));
        }
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Dict)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictPut, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let Ok(ver) = rr.read_u64() {
                for (k, v) in pairs {
                    dict.apply_cache_put(k, v, ver);
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_ms();
        let durable = durable_flag || entry.meta.durable_default;
        if durable && !pairs.is_empty() {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(64 + pairs.len() * 32);
            w.write_u8(WAL_CMD_DICT_PUT);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            w.write_u32(pairs.len() as u32);
            let inline = self.inline_wal_values();
            for (k, v) in &pairs {
                w.write_bytes(k);
                self.spiller.encode_wal_value(v, inline, &mut w)?;
            }
            self.commit_wal_bytes(w.as_slice())?;
        }

        let (version, written) = dict.put_batch(pairs, now_ms);
        out.write_u64(version);
        out.write_u32(written);
        Ok(())
    }

    fn handle_dict_delete(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(4)?;
        let mut keys = Vec::with_capacity(count);
        for _ in 0..count {
            keys.push(r.read_bytes_vec()?);
        }
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Dict)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictDelete, flags, payload)?;
            for k in &keys {
                dict.apply_cache_delete(k);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_ms();
        let durable = durable_flag || entry.meta.durable_default;
        if durable && !keys.is_empty() {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(32 + keys.len() * 16);
            w.write_u8(WAL_CMD_DICT_DELETE);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            w.write_u32(keys.len() as u32);
            for k in &keys {
                w.write_bytes(k);
            }
            self.commit_wal_bytes(w.as_slice())?;
        }

        let (deleted, version) = dict.delete_batch(&keys, now_ms);
        out.write_u32(deleted);
        out.write_u64(version);
        Ok(())
    }

    fn handle_dict_cas(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let key = r.read_bytes_vec()?;
        let expected = r.read_opt_bytes()?;
        let new_value = r.read_opt_bytes()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Dict)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictCas, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(swapped), Ok(ver)) = (rr.read_u8(), rr.read_u64())
                && swapped == 1
            {
                match &new_value {
                    Some(v) => {
                        if let Ok(sv) = self.spiller.store_slice(v) {
                            dict.apply_cache_put(key, sv, ver);
                        }
                    }
                    None => dict.apply_cache_delete(&key),
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_ms();
        let resp = dict.cas(
            key.clone(),
            expected.as_deref(),
            new_value.clone(),
            now_ms,
            &self.spiller,
        )?;

        if resp.swapped && (durable_flag || entry.meta.durable_default) {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(64);
            match &new_value {
                Some(bytes) => {
                    let sv = self.spiller.store_slice(bytes)?;
                    w.write_u8(WAL_CMD_DICT_PUT);
                    w.write_u64(object_id);
                    w.write_u64(now_ms);
                    w.write_u32(1);
                    w.write_bytes(&key);
                    self.spiller
                        .encode_wal_value(&sv, self.inline_wal_values(), &mut w)?;
                }
                None => {
                    w.write_u8(WAL_CMD_DICT_DELETE);
                    w.write_u64(object_id);
                    w.write_u64(now_ms);
                    w.write_u32(1);
                    w.write_bytes(&key);
                }
            }
            self.commit_wal_bytes(w.as_slice())?;
        }

        out.write_u8(u8::from(resp.swapped));
        out.write_u64(resp.version);
        out.write_opt_bytes(resp.current.as_deref());
        Ok(())
    }

    fn handle_dict_keys(
        &self,
        flags: u16,
        stale_ok: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let prefix = r.read_bytes_slice()?;
        let cursor = r.read_u64()?;
        let limit = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Dict)?;
        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(&entry, Opcode::DictKeys, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        let resp = dict.keys(prefix, cursor, limit);
        out.write_u64(resp.next_cursor);
        out.write_u8(u8::from(resp.done));
        out.write_u64(resp.total_len);
        out.write_u32(resp.keys.len() as u32);
        for k in resp.keys {
            out.write_bytes(&k);
        }
        Ok(())
    }

    fn handle_dict_tx(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let rc = r.read_checked_count(12)?;
        let mut read_checks = Vec::with_capacity(rc);
        for _ in 0..rc {
            let k = r.read_bytes_vec()?;
            let expected_ver = r.read_u64()?;
            read_checks.push((k, expected_ver));
        }
        let wc = r.read_checked_count(5)?;
        let mut writes = Vec::with_capacity(wc);
        for _ in 0..wc {
            let op = r.read_u8()?;
            let key = r.read_bytes_vec()?;
            match op {
                1 => {
                    let value = r.read_bytes_vec()?;
                    writes.push(DictTxWrite::Put { key, value });
                }
                2 => {
                    writes.push(DictTxWrite::Delete { key });
                }
                other => {
                    return Err(DataError::InvalidFrame(format!(
                        "invalid DictTx write op {other}"
                    )));
                }
            }
        }
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Dict)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictTx, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(committed), Ok(ver)) = (rr.read_u8(), rr.read_u64())
                && committed == 1
            {
                for w in writes {
                    match w {
                        DictTxWrite::Put { key, value } => {
                            if let Ok(sv) = self.spiller.store_owned(value) {
                                dict.apply_cache_put(key, sv, ver);
                            }
                        }
                        DictTxWrite::Delete { key } => dict.apply_cache_delete(&key),
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let writes_for_wal = if durable { Some(writes.clone()) } else { None };
        let new_version = dict.tx(&read_checks, writes, now_ms, &self.spiller)?;

        if let Some(wal_writes) = writes_for_wal {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(64 + wal_writes.len() * 32);
            w.write_u8(WAL_CMD_DICT_TX);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            w.write_u32(wal_writes.len() as u32);
            let inline = self.inline_wal_values();
            for item in wal_writes {
                match item {
                    DictTxWrite::Put { key, value } => {
                        w.write_u8(1);
                        w.write_bytes(&key);
                        let sv = self.spiller.store_owned(value)?;
                        self.spiller.encode_wal_value(&sv, inline, &mut w)?;
                    }
                    DictTxWrite::Delete { key } => {
                        w.write_u8(2);
                        w.write_bytes(&key);
                    }
                }
            }
            self.commit_wal_bytes(w.as_slice())?;
        }

        out.write_u8(1);
        out.write_u64(new_version);
        Ok(())
    }

    fn handle_dict_len(
        &self,
        flags: u16,
        stale_ok: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Dict)?;
        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(&entry, Opcode::DictLen, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        out.write_u64(dict.len());
        Ok(())
    }

    fn handle_dict_clear(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Dict)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictClear, flags, payload)?;
            dict.clear(self.clock.now_ms());
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_ms();
        let (cleared, version) = dict.clear(now_ms);
        if cleared > 0 && (durable_flag || entry.meta.durable_default) {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(24);
            w.write_u8(WAL_CMD_DICT_CLEAR);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            self.commit_wal_bytes(w.as_slice())?;
        }
        out.write_u64(cleared);
        out.write_u64(version);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Counter (0x04xx)
    // -----------------------------------------------------------------------

    fn handle_counter_add(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let delta = r.read_i64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Counter)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::CounterAdd, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let Ok(val) = rr.read_i64() {
                counter.apply_cache_value(val);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let val = counter.add(delta)?;
        if durable_flag || entry.meta.durable_default {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(24);
            w.write_u8(WAL_CMD_COUNTER_ADD);
            w.write_u64(object_id);
            w.write_i64(delta);
            self.commit_wal_bytes(w.as_slice())?;
        }
        out.write_i64(val);
        Ok(())
    }

    fn handle_counter_get(
        &self,
        flags: u16,
        stale_ok: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Counter)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(&entry, Opcode::CounterGet, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let Ok(val) = rr.read_i64() {
                counter.apply_cache_value(val);
            }
            out.write_raw(&resp);
            return Ok(());
        }
        out.write_i64(counter.get());
        Ok(())
    }

    fn handle_counter_set(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let value = r.read_i64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Counter)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::CounterSet, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(_prev), Ok(val)) = (rr.read_i64(), rr.read_i64()) {
                counter.apply_cache_value(val);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let (prev, val) = counter.set(value)?;
        if durable_flag || entry.meta.durable_default {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(24);
            w.write_u8(WAL_CMD_COUNTER_SET);
            w.write_u64(object_id);
            w.write_i64(val);
            self.commit_wal_bytes(w.as_slice())?;
        }
        out.write_i64(prev);
        out.write_i64(val);
        Ok(())
    }

    fn handle_counter_cas(
        &self,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let expected = r.read_i64()?;
        let new_value = r.read_i64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Counter)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::CounterCas, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(_swapped), Ok(cur)) = (rr.read_u8(), rr.read_i64()) {
                counter.apply_cache_value(cur);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let resp = counter.cas(expected, new_value)?;
        if resp.swapped && (durable_flag || entry.meta.durable_default) {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(24);
            w.write_u8(WAL_CMD_COUNTER_SET);
            w.write_u64(object_id);
            w.write_i64(resp.current_value);
            self.commit_wal_bytes(w.as_slice())?;
        }
        out.write_u8(u8::from(resp.swapped));
        out.write_i64(resp.current_value);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Lock / RLock / RWLock (0x05xx) — ALWAYS durable!
    // -----------------------------------------------------------------------

    fn handle_lock_acquire(
        &self,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let mode_raw = r.read_u8()?;
        let mode = LockMode::from_u8(mode_raw)
            .ok_or_else(|| DataError::InvalidArgument(format!("unknown lock mode {mode_raw}")))?;
        let ttl_ms = r.read_u64()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_lock_object(object_id)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::LockAcquire, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let resp = lock.acquire(
            holder_id,
            mode,
            ttl_ms,
            wait_ms,
            self.clock.as_ref(),
            &self.shutdown,
            cancel_ref,
        )?;

        // Locks ALWAYS commit durably through the WAL + regional quorum.
        self.ensure_object_logged(&entry)?;
        let mut w = BinWriter::with_capacity(64 + holder_id.len());
        w.write_u8(WAL_CMD_LOCK_GRANT);
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u8(mode as u8);
        w.write_u64(resp.fencing_token);
        w.write_u64(resp.expires_at_ms);
        w.write_u32(resp.reentrant_depth);
        self.commit_wal_bytes(w.as_slice())?;

        out.write_u64(resp.fencing_token);
        out.write_u64(resp.expires_at_ms);
        out.write_u32(resp.reentrant_depth);
        Ok(())
    }

    fn handle_lock_release(
        &self,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let fencing_token = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_lock_object(object_id)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::LockRelease, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let remaining_depth = lock.release(holder_id, fencing_token, self.clock.now_ms())?;

        self.ensure_object_logged(&entry)?;
        let mut w = BinWriter::with_capacity(48 + holder_id.len());
        w.write_u8(WAL_CMD_LOCK_RELEASE);
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u64(fencing_token);
        w.write_u32(remaining_depth);
        self.commit_wal_bytes(w.as_slice())?;

        out.write_u32(remaining_depth);
        Ok(())
    }

    fn handle_lock_renew(
        &self,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let fencing_token = r.read_u64()?;
        let ttl_ms = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_lock_object(object_id)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::LockRenew, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let resp = lock.renew(holder_id, fencing_token, ttl_ms, self.clock.now_ms())?;

        self.ensure_object_logged(&entry)?;
        let mut w = BinWriter::with_capacity(48 + holder_id.len());
        w.write_u8(WAL_CMD_LOCK_RENEW);
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u64(resp.fencing_token);
        w.write_u64(resp.expires_at_ms);
        self.commit_wal_bytes(w.as_slice())?;

        out.write_u64(resp.fencing_token);
        out.write_u64(resp.expires_at_ms);
        Ok(())
    }

    fn handle_lock_check(
        &self,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let fencing_token = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_lock_object(object_id)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::LockCheck, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let resp = lock.check(holder_id, fencing_token, self.clock.now_ms())?;
        out.write_u64(resp.fencing_token);
        out.write_u64(resp.expires_at_ms);
        out.write_u32(resp.reentrant_depth);
        out.write_u8(u8::from(resp.recall_pending));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Future (0x06xx) — ALWAYS durable!
    // -----------------------------------------------------------------------

    fn handle_future_resolve(
        &self,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let write_token = r.read_u128()?;
        let is_error = r.read_bool_u8("is_error")?;
        let error_code = r.read_u32()?;
        let val_slice = r.read_bytes_slice()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Future)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::FutureResolve, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let stored = self.spiller.store_slice(val_slice)?;
        let now_ms = self.clock.now_ms();
        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let resolved_at_ms =
            fut.resolve(write_token, is_error, error_code, stored.clone(), now_ms)?;

        // Futures ALWAYS commit durably through the WAL + regional quorum.
        self.ensure_object_logged(&entry)?;
        let mut w = BinWriter::with_capacity(64 + stored.byte_len().min(4096));
        w.write_u8(WAL_CMD_FUTURE_RESOLVE);
        w.write_u64(object_id);
        w.write_u64(resolved_at_ms);
        w.write_u8(u8::from(is_error));
        w.write_u32(error_code);
        self.spiller
            .encode_wal_value(&stored, self.inline_wal_values(), &mut w)?;
        self.commit_wal_bytes(w.as_slice())?;

        out.write_u64(resolved_at_ms);
        Ok(())
    }

    fn handle_future_await(
        &self,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let read_token = r.read_u128()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Future)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::FutureAwait, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let resp = fut.await_result(
            read_token,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            cancel_ref,
        )?;
        out.write_u8(u8::from(resp.resolved));
        out.write_u8(u8::from(resp.is_error));
        out.write_u32(resp.error_code);
        out.write_bytes(&resp.payload);
        Ok(())
    }

    fn handle_future_subscribe(
        &self,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let read_token = r.read_u128()?;
        let subscriber_id = r.read_str_slice()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Future)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::FutureSubscribe, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let (newly_registered, delivery_id, already_acked) =
            fut.register_subscriber(read_token, subscriber_id)?;

        if newly_registered {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(32 + subscriber_id.len());
            w.write_u8(WAL_CMD_FUTURE_SUBSCRIBE);
            w.write_u64(object_id);
            w.write_str(subscriber_id);
            w.write_u64(delivery_id);
            self.commit_wal_bytes(w.as_slice())?;
        }

        if already_acked {
            out.write_u8(0);
            out.write_u64(0);
            out.write_u8(0);
            out.write_u32(0);
            out.write_bytes(&[]);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let resp = fut.wait_delivery(
            subscriber_id,
            delivery_id,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            cancel_ref,
        )?;
        out.write_u8(u8::from(resp.delivered));
        out.write_u64(resp.delivery_id);
        out.write_u8(u8::from(resp.is_error));
        out.write_u32(resp.error_code);
        out.write_bytes(&resp.payload);
        Ok(())
    }

    fn handle_future_ack_notification(
        &self,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let delivery_id = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(object_id, ObjectKind::Future)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp =
                self.forward_object_op(&entry, Opcode::FutureAckNotification, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let acked = fut.ack_notification(delivery_id);
        if acked {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(24);
            w.write_u8(WAL_CMD_FUTURE_ACK);
            w.write_u64(object_id);
            w.write_u64(delivery_id);
            self.commit_wal_bytes(w.as_slice())?;
        }
        out.write_u8(u8::from(acked));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Replication & Cross-Region Sync (0x07xx)
    // -----------------------------------------------------------------------

    fn handle_sync_dict_delta(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let namespace = r.read_string()?;
        let name = r.read_string()?;
        let _source_region_id = r.read_u32()?;
        let entry_count = r.read_checked_count(25)?;
        let mut deltas = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            let key = r.read_bytes_vec()?;
            let deleted = r.read_bool_u8("deleted")?;
            let hlc_ms = r.read_u64()?;
            let logical = r.read_u32()?;
            let region_id = r.read_u32()?;
            let value = r.read_bytes_vec()?;
            deltas.push(DictDeltaEntry {
                key,
                deleted,
                hlc_ms,
                logical,
                region_id,
                value,
            });
        }
        r.finish()?;

        if name.is_empty() {
            return Err(DataError::InvalidArgument(
                "SyncDictDelta requires a named Dict".into(),
            ));
        }

        let opened = self.create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Dict,
            namespace,
            name,
        ))?;
        let entry = self.lookup_object_kind(opened.object_id, ObjectKind::Dict)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        let merged = dict.merge_delta(deltas.clone(), &self.spiller)?;
        if merged > 0 && entry.meta.durable_default {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(64 + deltas.len() * 32);
            w.write_u8(WAL_CMD_DICT_MERGE_DELTA);
            w.write_u64(opened.object_id);
            w.write_u32(deltas.len() as u32);
            for d in &deltas {
                w.write_bytes(&d.key);
                w.write_u8(u8::from(d.deleted));
                w.write_u64(d.hlc_ms);
                w.write_u32(d.logical);
                w.write_u32(d.region_id);
                w.write_bytes(&d.value);
            }
            self.commit_wal_bytes(w.as_slice())?;
        }
        out.write_u32(merged);
        Ok(())
    }

    fn handle_sync_counter_delta(
        &self,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let namespace = r.read_string()?;
        let name = r.read_string()?;
        let _source_region_id = r.read_u32()?;
        let slot_count = r.read_checked_count(20)?;
        let mut slots = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            let region_id = r.read_u32()?;
            let pos = r.read_u64()?;
            let neg = r.read_u64()?;
            slots.push(CounterDeltaSlot {
                region_id,
                pos,
                neg,
            });
        }
        r.finish()?;

        if name.is_empty() {
            return Err(DataError::InvalidArgument(
                "SyncCounterDelta requires a named Counter".into(),
            ));
        }

        let opened = self.create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Counter,
            namespace,
            name,
        ))?;
        let entry = self.lookup_object_kind(opened.object_id, ObjectKind::Counter)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        let merged_value = counter.merge_delta(&slots);
        if entry.meta.durable_default && !slots.is_empty() {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(24 + slots.len() * 20);
            w.write_u8(WAL_CMD_COUNTER_MERGE_DELTA);
            w.write_u64(opened.object_id);
            w.write_u32(slots.len() as u32);
            for s in &slots {
                w.write_u32(s.region_id);
                w.write_u64(s.pos);
                w.write_u64(s.neg);
            }
            self.commit_wal_bytes(w.as_slice())?;
        }
        out.write_i64(merged_value);
        Ok(())
    }

    fn handle_replicate_log_batch(
        &self,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let leader_term = r.read_u64()?;
        let prev_log_index = r.read_u64()?;
        let commit_index = r.read_u64()?;
        let entry_count = r.read_checked_count(20)?;
        let mut entries = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            let index = r.read_u64()?;
            let term = r.read_u64()?;
            let data = r.read_bytes_vec()?;
            entries.push((index, term, data));
        }
        r.finish()?;

        let local_term = self.log.leader_term().0;
        let local_last = self.log.last_index();
        if leader_term < local_term {
            out.write_u8(0);
            out.write_u64(local_last);
            out.write_u64(local_term);
            return Ok(());
        }
        if leader_term > local_term {
            self.log.advance_leader_term(LeaderTerm(leader_term))?;
        }
        if prev_log_index > local_last {
            out.write_u8(0);
            out.write_u64(local_last);
            out.write_u64(self.log.leader_term().0);
            return Ok(());
        }

        // Persist replicated entries into local WAL, then apply committed entries in index order.
        let mut applied_guard = self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
        let mut new_last = local_last;
        for (idx, term, data) in entries {
            if idx > new_last {
                new_last = self.log.append_replicated(idx, LeaderTerm(term), &data)?;
            }
            if idx <= commit_index && idx > *applied_guard {
                self.apply_wal_command(&data)?;
                *applied_guard = idx;
            }
        }
        // Apply any previously-persisted entries newly covered by `commit_index`.
        let apply_target = commit_index.min(new_last);
        if apply_target > *applied_guard {
            let pending = self.log.replay_from(*applied_guard + 1)?;
            for e in pending {
                if e.index > apply_target {
                    break;
                }
                self.apply_wal_command(&e.payload)?;
                *applied_guard = e.index;
            }
        }

        out.write_u8(1);
        out.write_u64(new_last);
        out.write_u64(self.log.leader_term().0);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Deterministic WAL Command Replay (Startup Recovery + Follower Apply)
    // -----------------------------------------------------------------------

    fn apply_wal_command(&self, bytes: &[u8]) -> Result<(), DataError> {
        let mut r = BinReader::new(bytes);
        let cmd = r.read_u8()?;
        match cmd {
            WAL_CMD_CREATE_OBJECT => {
                let object_id = r.read_u64()?;
                let req = CreateOrOpenReq::decode(&mut r)?;
                let read_token = r.read_u128()?;
                let write_token = r.read_u128()?;
                r.finish()?;

                let body = build_primitive_body(&req, self.cfg.region_id, read_token, write_token)?;
                let ephemeral = req.name.is_empty();
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                if object_id >= cat.next_object_id {
                    cat.next_object_id = object_id + 1;
                }
                if cat.by_id.contains_key(&object_id) {
                    return Ok(());
                }
                let meta = ObjectMeta {
                    object_id,
                    kind: req.kind,
                    namespace: req.namespace.clone(),
                    name: req.name.clone(),
                    ephemeral,
                    session_id: 0,
                    standalone_expires_at_ms: None,
                    consistency: req.consistency,
                    durable_default: req.durable_default || req.kind.always_durable(),
                    home_region: if req.home_region.is_empty() {
                        self.cfg.region_name.clone()
                    } else {
                        req.home_region.clone()
                    },
                    remote_object_id: None,
                };
                let entry = Arc::new(ObjectEntry {
                    meta,
                    create_params: req.clone(),
                    logged_in_wal: AtomicBool::new(true),
                    body,
                });
                cat.by_id.insert(object_id, entry);
                if !ephemeral {
                    cat.by_name.insert((req.namespace, req.name), object_id);
                }
            }
            WAL_CMD_DELETE_OBJECT => {
                let object_id = r.read_u64()?;
                r.finish()?;
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = cat.by_id.remove(&object_id)
                    && !entry.meta.ephemeral
                {
                    cat.by_name
                        .remove(&(entry.meta.namespace.clone(), entry.meta.name.clone()));
                }
            }
            WAL_CMD_RING_APPEND => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(5)?;
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push(self.spiller.decode_wal_value(&mut r)?);
                }
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Ring)
                    && let PrimitiveBody::Ring(ref ring) = entry.body
                {
                    ring.append_batch(items);
                }
            }
            WAL_CMD_QUEUE_PUT => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(5)?;
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push(self.spiller.decode_wal_value(&mut r)?);
                }
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Queue)
                    && let PrimitiveBody::Queue(ref q) = entry.body
                {
                    q.put_batch(items);
                }
            }
            WAL_CMD_QUEUE_ACK_SEQS => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(8)?;
                let mut seqs = Vec::with_capacity(count);
                for _ in 0..count {
                    seqs.push(r.read_u64()?);
                }
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Queue)
                    && let PrimitiveBody::Queue(ref q) = entry.body
                {
                    q.replay_ack_seqs(&seqs);
                }
            }
            WAL_CMD_DICT_PUT => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let count = r.read_checked_count(9)?;
                let mut pairs = Vec::with_capacity(count);
                for _ in 0..count {
                    let k = r.read_bytes_vec()?;
                    let v = self.spiller.decode_wal_value(&mut r)?;
                    pairs.push((k, v));
                }
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Dict)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.put_batch(pairs, now_ms);
                }
            }
            WAL_CMD_DICT_DELETE => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let count = r.read_checked_count(4)?;
                let mut keys = Vec::with_capacity(count);
                for _ in 0..count {
                    keys.push(r.read_bytes_vec()?);
                }
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Dict)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.delete_batch(&keys, now_ms);
                }
            }
            WAL_CMD_DICT_CLEAR => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Dict)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.clear(now_ms);
                }
            }
            WAL_CMD_DICT_MERGE_DELTA => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(25)?;
                let mut deltas = Vec::with_capacity(count);
                for _ in 0..count {
                    let key = r.read_bytes_vec()?;
                    let deleted = r.read_bool_u8("deleted")?;
                    let hlc_ms = r.read_u64()?;
                    let logical = r.read_u32()?;
                    let region_id = r.read_u32()?;
                    let value = r.read_bytes_vec()?;
                    deltas.push(DictDeltaEntry {
                        key,
                        deleted,
                        hlc_ms,
                        logical,
                        region_id,
                        value,
                    });
                }
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Dict)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    let _ = d.merge_delta(deltas, &self.spiller);
                }
            }
            WAL_CMD_DICT_TX => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let count = r.read_checked_count(5)?;
                enum TxReplayOp {
                    Put(Vec<u8>, StoredValue),
                    Delete(Vec<u8>),
                }
                let mut ops = Vec::with_capacity(count);
                for _ in 0..count {
                    let op = r.read_u8()?;
                    let k = r.read_bytes_vec()?;
                    match op {
                        1 => {
                            let v = self.spiller.decode_wal_value(&mut r)?;
                            ops.push(TxReplayOp::Put(k, v));
                        }
                        2 => ops.push(TxReplayOp::Delete(k)),
                        other => {
                            return Err(DataError::InvalidFrame(format!(
                                "invalid WAL_CMD_DICT_TX op {other}"
                            )));
                        }
                    }
                }
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Dict)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    for op in ops {
                        match op {
                            TxReplayOp::Put(k, v) => {
                                d.put_batch(vec![(k, v)], now_ms);
                            }
                            TxReplayOp::Delete(k) => {
                                d.delete_batch(&[k], now_ms);
                            }
                        }
                    }
                }
            }
            WAL_CMD_COUNTER_SET => {
                let object_id = r.read_u64()?;
                let value = r.read_i64()?;
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Counter)
                    && let PrimitiveBody::Counter(ref c) = entry.body
                {
                    let _ = c.set(value);
                }
            }
            WAL_CMD_COUNTER_ADD => {
                let object_id = r.read_u64()?;
                let delta = r.read_i64()?;
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Counter)
                    && let PrimitiveBody::Counter(ref c) = entry.body
                {
                    let _ = c.add(delta);
                }
            }
            WAL_CMD_COUNTER_MERGE_DELTA => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(20)?;
                let mut slots = Vec::with_capacity(count);
                for _ in 0..count {
                    let region_id = r.read_u32()?;
                    let pos = r.read_u64()?;
                    let neg = r.read_u64()?;
                    slots.push(CounterDeltaSlot {
                        region_id,
                        pos,
                        neg,
                    });
                }
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Counter)
                    && let PrimitiveBody::Counter(ref c) = entry.body
                {
                    c.merge_delta(&slots);
                }
            }
            WAL_CMD_LOCK_GRANT => {
                let object_id = r.read_u64()?;
                let holder_id = r.read_string()?;
                let mode_raw = r.read_u8()?;
                let mode = LockMode::from_u8(mode_raw).ok_or_else(|| {
                    DataError::InvalidFrame(format!("invalid WAL lock mode {mode_raw}"))
                })?;
                let fencing_token = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                let reentrant_depth = r.read_u32()?;
                r.finish()?;
                if let Ok(entry) = self.lookup_lock_object(object_id)
                    && let PrimitiveBody::Lock(ref l) = entry.body
                {
                    l.replay_grant(
                        holder_id,
                        mode,
                        fencing_token,
                        expires_at_ms,
                        reentrant_depth,
                    );
                }
            }
            WAL_CMD_LOCK_RENEW => {
                let object_id = r.read_u64()?;
                let holder_id = r.read_str_slice()?;
                let fencing_token = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                r.finish()?;
                if let Ok(entry) = self.lookup_lock_object(object_id)
                    && let PrimitiveBody::Lock(ref l) = entry.body
                {
                    l.replay_renew(holder_id, fencing_token, expires_at_ms);
                }
            }
            WAL_CMD_LOCK_RELEASE => {
                let object_id = r.read_u64()?;
                let holder_id = r.read_str_slice()?;
                let fencing_token = r.read_u64()?;
                let remaining_depth = r.read_u32()?;
                r.finish()?;
                if let Ok(entry) = self.lookup_lock_object(object_id)
                    && let PrimitiveBody::Lock(ref l) = entry.body
                {
                    l.replay_release(holder_id, fencing_token, remaining_depth);
                }
            }
            WAL_CMD_FUTURE_RESOLVE => {
                let object_id = r.read_u64()?;
                let resolved_at_ms = r.read_u64()?;
                let is_error = r.read_bool_u8("is_error")?;
                let error_code = r.read_u32()?;
                let payload = self.spiller.decode_wal_value(&mut r)?;
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Future)
                    && let PrimitiveBody::Future(ref f) = entry.body
                {
                    f.replay_resolve(resolved_at_ms, is_error, error_code, payload);
                }
            }
            WAL_CMD_FUTURE_SUBSCRIBE => {
                let object_id = r.read_u64()?;
                let subscriber_id = r.read_string()?;
                let delivery_id = r.read_u64()?;
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Future)
                    && let PrimitiveBody::Future(ref f) = entry.body
                {
                    f.replay_subscriber(subscriber_id, delivery_id);
                }
            }
            WAL_CMD_FUTURE_ACK => {
                let object_id = r.read_u64()?;
                let delivery_id = r.read_u64()?;
                r.finish()?;
                if let Ok(entry) = self.lookup_object_kind(object_id, ObjectKind::Future)
                    && let PrimitiveBody::Future(ref f) = entry.body
                {
                    f.ack_notification(delivery_id);
                }
            }
            other => {
                return Err(DataError::InvalidFrame(format!(
                    "unknown WAL command tag {other}"
                )));
            }
        }
        Ok(())
    }
}

struct StreamCancelGuard<'a> {
    svc: &'a DataService,
    stream_id: u64,
    flag: Arc<AtomicBool>,
}

impl Drop for StreamCancelGuard<'_> {
    fn drop(&mut self) {
        let mut map = self
            .svc
            .inflight_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(&self.stream_id);
    }
}

fn build_primitive_body(
    req: &CreateOrOpenReq,
    region_id: u32,
    read_token: u128,
    write_token: u128,
) -> Result<PrimitiveBody, DataError> {
    match req.kind {
        ObjectKind::Ring => Ok(PrimitiveBody::Ring(RingObject::new(
            req.capacity,
            req.max_bytes,
        ))),
        ObjectKind::Queue => {
            let single_reader = (req.obj_flags & OBJ_FLAG_SINGLE_READER) != 0;
            Ok(PrimitiveBody::Queue(QueueObject::new(
                single_reader,
                req.ttl_ms,
                req.capacity,
            )))
        }
        ObjectKind::Dict => Ok(PrimitiveBody::Dict(DictObject::new(
            req.consistency,
            region_id,
        ))),
        ObjectKind::Counter => Ok(PrimitiveBody::Counter(CounterObject::new(
            req.consistency,
            region_id,
            req.min_val,
            req.max_val,
        )?)),
        ObjectKind::Lock | ObjectKind::RLock | ObjectKind::RWLock => {
            Ok(PrimitiveBody::Lock(LockObject::new(req.kind, req.ttl_ms)))
        }
        ObjectKind::Future => Ok(PrimitiveBody::Future(FutureObject::new(
            read_token,
            write_token,
        ))),
    }
}

fn encode_wal_create_object(
    w: &mut BinWriter,
    object_id: u64,
    req: &CreateOrOpenReq,
    read_token: u128,
    write_token: u128,
) {
    w.write_u8(WAL_CMD_CREATE_OBJECT);
    w.write_u64(object_id);
    req.encode(w);
    w.write_u128(read_token);
    w.write_u128(write_token);
}
