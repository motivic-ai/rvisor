use super::*;

pub(super) enum PrimitiveBody {
    Ring(RingObject),
    Queue(Box<QueueObject>),
    Dict(Box<DictObject>),
    Counter(CounterObject),
    Lock(LockObject),
    Future(FutureObject),
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Retirement {
    Deleted = 1,
    Resynced = 2,
    /// Rolled back while an append of its creation could still commit.
    Unconfirmed = 3,
    /// A `WAL_CMD_DELETE_OBJECT` append ended with an unknown outcome (`Timeout`/`Io`).
    DeleteUnconfirmed = 4,
}

impl Retirement {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Deleted),
            2 => Some(Self::Resynced),
            3 => Some(Self::Unconfirmed),
            4 => Some(Self::DeleteUnconfirmed),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct DurableGate {
    pub(super) serial_pending: bool,
    // Captured before state-dependent preparation can observe a predecessor's pins.
    pub(super) generation: u64,
    /// The generation to depend on: set only when a slot was waiting at that moment.
    pub(super) dependency: Option<u64>,
}

pub(super) struct ObjectEntry {
    pub(super) meta: ObjectMeta,
    pub(super) create_params: CreateOrOpenReq,
    /// Raft term in which this entry was created or restored (`0` for local WAL / pre-sync).
    pub(super) synced_term: u64,
    /// Fast-path Acquire load ONLY flipped to `true` AFTER `WAL_CMD_CREATE_OBJECT` has committed.
    pub(super) logged_in_wal_fast: AtomicBool,
    /// Key of this entry in `ReaperRegistry`, unique per entry: a snapshot restore builds new
    /// entries under the same object ids, and the two must not share a registry slot.
    pub(super) reaper_key: u64,
    /// `REAPER_IDLE`, `REAPER_REGISTERED` (in `local` for Ring/Dict, `leader` for Queue/Lock) or
    /// `REAPER_RETIRED` (left the catalog; never registered again). Written only under the
    /// registry lock of the entry's kind.
    pub(super) reaper_state: AtomicU8,
    /// Atomic retirement state (`0` = live, otherwise [`Retirement`] discriminant). Stored outside
    /// `durable_gate` so WAL replay (which holds `applied_index`) can retire deleted entries
    /// without violating the `durable_gate -> applied_index` lock order.
    pub(super) retired: AtomicU8,
    /// Serializes `WAL_CMD_CREATE_OBJECT` logging so no concurrent thread can race ahead of it.
    pub(super) wal_create_mu: Mutex<bool>,
    /// An append of the CREATE ended in `Timeout`, so it can still commit.
    pub(super) create_append_timed_out: AtomicBool,
    /// Per-object durable write gate serializing durable WAL append + in-memory mutation order.
    /// Untouched on non-durable hot paths (`durable == false`).
    pub(super) durable_gate: Mutex<DurableGate>,
    /// Ordered post-sync apply queue for local WAL group-commit and Raft pipelining.
    pub(super) pending_applies: Arc<DurableApplyQueue>,
    /// Every record ordered on this object below this log index has been applied.
    pub(super) settled_through: AtomicU64,
    pub(super) body: PrimitiveBody,
}

impl Drop for ObjectEntry {
    fn drop(&mut self) {
        if let Some(registry) = self.pending_applies.registry.upgrade() {
            registry
                .live
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.reaper_key);
        }
    }
}

impl ObjectEntry {
    pub(super) fn registered(
        queues: &Arc<ApplyQueues>,
        meta: ObjectMeta,
        create_params: CreateOrOpenReq,
        logged: bool,
        synced_term: u64,
        body: PrimitiveBody,
    ) -> Arc<Self> {
        let reaper_key = NEXT_REAPER_KEY.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(Self {
            pending_applies: DurableApplyQueue::new(queues, meta.object_id),
            meta,
            create_params,
            synced_term,
            logged_in_wal_fast: AtomicBool::new(logged),
            reaper_key,
            reaper_state: AtomicU8::new(REAPER_IDLE),
            retired: AtomicU8::new(0),
            wal_create_mu: Mutex::new(logged),
            create_append_timed_out: AtomicBool::new(false),
            durable_gate: Mutex::default(),
            settled_through: AtomicU64::new(0),
            body,
        });
        queues
            .live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(reaper_key, Arc::downgrade(&entry));
        entry
    }

    #[inline]
    pub(super) fn reaper_registered(&self) -> bool {
        self.reaper_state.load(Ordering::Acquire) == REAPER_REGISTERED
    }

    #[inline]
    pub(super) fn retirement(&self) -> Option<Retirement> {
        Retirement::from_u8(self.retired.load(Ordering::Acquire))
    }

    #[inline]
    pub(super) fn retire_if_live(&self, r: Retirement) {
        let _ = self
            .retired
            .compare_exchange(0, r as u8, Ordering::AcqRel, Ordering::Acquire);
    }

    #[inline]
    pub(super) fn retire_deleted(&self) {
        self.retire_over_unconfirmed_delete(Retirement::Deleted);
    }

    #[inline]
    pub(super) fn retire_confirmed_deleted(&self) {
        let mut cur = self.retired.load(Ordering::Acquire);
        loop {
            if matches!(
                Retirement::from_u8(cur),
                Some(Retirement::Deleted | Retirement::Resynced)
            ) {
                return;
            }
            match self.retired.compare_exchange_weak(
                cur,
                Retirement::Deleted as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(next) => cur = next,
            }
        }
    }

    #[inline]
    pub(super) fn retire_resynced(&self) {
        self.retire_over_unconfirmed_delete(Retirement::Resynced);
    }

    #[inline]
    fn retire_over_unconfirmed_delete(&self, target: Retirement) {
        let mut cur = self.retired.load(Ordering::Acquire);
        loop {
            if matches!(
                Retirement::from_u8(cur),
                Some(Retirement::Deleted | Retirement::Resynced | Retirement::Unconfirmed)
            ) {
                return;
            }
            match self.retired.compare_exchange_weak(
                cur,
                target as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    pub(super) fn needs_local_tick(&self) -> bool {
        match &self.body {
            PrimitiveBody::Ring(r) => r.has_async_waiters_locked(),
            PrimitiveBody::Dict(d) => {
                d.has_scan_index_locked()
                    || d.has_change_log_locked()
                    || d.has_expiring_entries_locked()
            }
            PrimitiveBody::Queue(_)
            | PrimitiveBody::Lock(_)
            | PrimitiveBody::Future(_)
            | PrimitiveBody::Counter(_) => false,
        }
    }

    pub(super) fn needs_leader_tick(&self) -> bool {
        match &self.body {
            PrimitiveBody::Queue(q) => q.needs_tick(),
            PrimitiveBody::Lock(l) => l.needs_tick(),
            PrimitiveBody::Ring(_)
            | PrimitiveBody::Dict(_)
            | PrimitiveBody::Future(_)
            | PrimitiveBody::Counter(_) => false,
        }
    }

    pub(super) fn close_and_wake(&self) {
        match &self.body {
            PrimitiveBody::Ring(r) => r.close_and_wake(),
            PrimitiveBody::Queue(q) => {
                q.close_and_wake();
                self.pending_applies.wake_waiters();
            }
            PrimitiveBody::Lock(l) => l.close_and_wake(),
            PrimitiveBody::Future(f) => f.close_and_wake(),
            PrimitiveBody::Dict(d) => d.close_and_wake(),
            PrimitiveBody::Counter(_) => {}
        }
    }

    pub(super) fn wake_waiters(&self) {
        match &self.body {
            PrimitiveBody::Ring(r) => r.wake_waiters(),
            PrimitiveBody::Queue(q) => {
                q.wake_waiters();
                self.pending_applies.wake_waiters();
            }
            PrimitiveBody::Lock(l) => l.wake_waiters(),
            PrimitiveBody::Future(f) => f.wake_waiters(),
            PrimitiveBody::Dict(d) => d.wake_waiters(),
            PrimitiveBody::Counter(_) => {}
        }
    }

    pub(super) fn collect_live_blobs(&self, out: &mut HashSet<BlobId>) {
        match &self.body {
            PrimitiveBody::Ring(r) => r.collect_live_blobs(out),
            PrimitiveBody::Queue(q) => q.collect_live_blobs(out),
            PrimitiveBody::Dict(d) => d.collect_live_blobs(out),
            PrimitiveBody::Future(f) => f.collect_live_blobs(out),
            PrimitiveBody::Counter(_) | PrimitiveBody::Lock(_) => {}
        }
    }

    pub(super) fn logged_counter_error(&self, replicated: bool, err: DataError) -> DataError {
        if !replicated
            && !self.meta.durable_default
            && matches!(
                err,
                DataError::BoundViolated { .. } | DataError::InvalidArgument(_)
            )
        {
            DataError::Timeout(format!(
                "write is logged but the live counter could not take it: {err}"
            ))
        } else {
            err
        }
    }

    pub(super) fn needs_creation_record(&self, replicated: bool) -> bool {
        self.meta.remote_object_id.is_none()
            && (replicated || !self.meta.ephemeral || self.meta.durable_default)
    }

    pub(super) fn is_remote_global(&self, local_region: &str) -> bool {
        self.meta.consistency == Consistency::Global
            && !self.meta.home_region.is_empty()
            && self.meta.home_region != local_region
            && self.meta.remote_object_id.is_some()
    }

    /// Authoritative object id that signed [`rvisor_protocol::DataGrant`] entries name:
    /// the home region's id for a remote `Global` proxy entry, or this entry's local id.
    #[inline]
    pub(super) fn grant_object_id(&self) -> u64 {
        self.meta.remote_object_id.unwrap_or(self.meta.object_id)
    }
}

pub(super) struct CatalogState {
    pub(super) next_object_id: u64,
    pub(super) by_id: HashMap<u64, Arc<ObjectEntry>, FastBuildHasher>,
    /// Named objects grouped by namespace, each namespace ordered ascending by name.
    /// Sole owner of the name index (zero-allocation open lookups and ordered `ObjectScan` pages).
    pub(super) by_name: HashMap<String, BTreeMap<String, u64>, FastBuildHasher>,
}

impl CatalogState {
    #[inline]
    pub(super) fn get_by_name(&self, namespace: &str, name: &str) -> Option<u64> {
        self.by_name.get(namespace)?.get(name).copied()
    }

    #[inline]
    pub(super) fn insert_by_name(&mut self, namespace: &str, name: String, object_id: u64) {
        if let Some(ns_map) = self.by_name.get_mut(namespace) {
            ns_map.insert(name, object_id);
        } else {
            let mut ns_map = BTreeMap::new();
            ns_map.insert(name, object_id);
            self.by_name.insert(namespace.to_owned(), ns_map);
        }
    }

    #[inline]
    pub(super) fn remove_by_name(&mut self, namespace: &str, name: &str) {
        if let Some(ns_map) = self.by_name.get_mut(namespace) {
            ns_map.remove(name);
            if ns_map.is_empty() {
                self.by_name.remove(namespace);
            }
        }
    }
}

pub(super) fn build_primitive_body(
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
            Ok(PrimitiveBody::Queue(Box::new(QueueObject::new(
                single_reader,
                req.ttl_ms,
                req.capacity,
            ))))
        }
        ObjectKind::Dict => Ok(PrimitiveBody::Dict(Box::new(
            DictObject::new_with_retention(
                req.consistency,
                region_id,
                (read_token as u64) | 1,
                req.capacity,
                req.ttl_ms,
            ),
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

pub(super) fn encode_wal_create_object(
    w: &mut BinWriter,
    object_id: u64,
    req: &CreateOrOpenReq,
    read_token: u128,
    write_token: u128,
    standalone_expires_at_ms: Option<u64>,
) {
    w.write_u8(WAL_CMD_CREATE_OBJECT);
    w.write_u64(object_id);
    req.encode(w);
    w.write_u128(read_token);
    w.write_u128(write_token);
    // Optional trailing field, so records written before it existed still decode.
    if let Some(exp) = standalone_expires_at_ms {
        w.write_u64(exp);
    }
}
