use super::*;

pub(super) const REAPER_IDLE: u8 = 0;
pub(super) const REAPER_REGISTERED: u8 = 1;
pub(super) const REAPER_RETIRED: u8 = 2;
pub(super) static NEXT_REAPER_KEY: AtomicU64 = AtomicU64::new(1);

/// Coverage comparison between the full-catalog reference scan and [`ReaperRegistry`] for
/// invariant tests.
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReaperCoverageReport {
    pub missing_local: Vec<u64>,
    pub missing_leader: Vec<u64>,
    pub missing_standalone: Vec<(u64, u64)>,
    /// Objects whose registered state disagrees with their presence in the registry.
    pub inconsistent: Vec<u64>,
    pub full_scan_local: usize,
    pub full_scan_leader: usize,
    pub full_scan_standalone: usize,
    pub registered_local: usize,
    pub registered_leader: usize,
    pub registered_standalone: usize,
}

impl ReaperCoverageReport {
    pub fn is_complete(&self) -> bool {
        self.missing_local.is_empty()
            && self.missing_leader.is_empty()
            && self.missing_standalone.is_empty()
            && self.inconsistent.is_empty()
    }
}

/// Active-object registry for [`DataService::tick_reaper`], keyed by `ObjectEntry::reaper_key`.
///
/// Lock-order invariant: `local`, `leader`, and `standalone` are pure leaf locks (never held
/// while acquiring `catalog`, `sessions`, `durable_gate`, or any primitive inner lock). When
/// more than one is touched in the same scope (`restore_snapshot_unlocked`, audit), they are
/// acquired in fixed order `local -> leader -> standalone`.
///
/// On a follower `leader` is a superset of what a tick would find: a lease that runs out or is
/// force-released with its session writes no record, so the lock stays registered until a
/// release, a delete, a restore, or this node's first tick as leader.
pub(super) struct ReaperRegistry {
    local: Mutex<ReaperMap>,
    pub(super) leader: Mutex<ReaperMap>,
    /// `(expires_at_ms, object_id, reaper_key)`.
    pub(super) standalone: Mutex<BTreeSet<(u64, u64, u64)>>,
    visit_count: AtomicU64,
}

pub(super) type ReaperMap = HashMap<u64, Weak<ObjectEntry>, FastBuildHasher>;

impl ReaperRegistry {
    pub(super) fn new() -> Self {
        Self {
            local: Mutex::new(HashMap::with_hasher(FastBuildHasher::new())),
            leader: Mutex::new(HashMap::with_hasher(FastBuildHasher::new())),
            standalone: Mutex::new(BTreeSet::new()),
            visit_count: AtomicU64::new(0),
        }
    }

    #[inline]
    fn register_in(map_mu: &Mutex<ReaperMap>, entry: &Arc<ObjectEntry>) {
        if entry.reaper_state.load(Ordering::Acquire) != REAPER_IDLE {
            return;
        }
        let mut g = map_mu.lock().unwrap_or_else(|e| e.into_inner());
        if entry.reaper_state.load(Ordering::Acquire) != REAPER_IDLE {
            return;
        }
        g.insert(entry.reaper_key, Arc::downgrade(entry));
        entry
            .reaper_state
            .store(REAPER_REGISTERED, Ordering::Release);
    }

    #[inline]
    pub(super) fn register_local(&self, entry: &Arc<ObjectEntry>) {
        Self::register_in(&self.local, entry);
    }

    #[inline]
    pub(super) fn register_leader(&self, entry: &Arc<ObjectEntry>) {
        Self::register_in(&self.leader, entry);
    }

    /// Remove `entry` and leave it in `state`. Returns whether it was registered.
    fn remove_in(map_mu: &Mutex<ReaperMap>, entry: &ObjectEntry, state: u8) -> bool {
        let mut g = map_mu.lock().unwrap_or_else(|e| e.into_inner());
        let prev = entry.reaper_state.load(Ordering::Acquire);
        if prev == REAPER_RETIRED {
            return false;
        }
        g.remove(&entry.reaper_key);
        entry.reaper_state.store(state, Ordering::Release);
        if g.is_empty() && g.capacity() > 1024 {
            g.shrink_to(0);
        }
        prev == REAPER_REGISTERED
    }

    /// Race-free unregister protocol (zero lock nesting):
    /// 1. Remove from the registry map and set `REAPER_IDLE` under the leaf lock.
    /// 2. Re-check `needs_tick()` under the primitive's own lock, synchronizing with any mutator
    ///    that raced with step 1: either the mutator locked the primitive first (so step 2 sees
    ///    its state and re-registers) or step 2 unlocked first (so the mutator's `Acquire` load
    ///    sees `REAPER_IDLE` and re-registers).
    fn unregister_local_if_idle(&self, entry: &Arc<ObjectEntry>) {
        if Self::remove_in(&self.local, entry, REAPER_IDLE) && entry.needs_local_tick() {
            self.register_local(entry);
        }
    }

    pub(super) fn unregister_leader_if_idle(&self, entry: &Arc<ObjectEntry>) {
        if Self::remove_in(&self.leader, entry, REAPER_IDLE) && entry.needs_leader_tick() {
            self.register_leader(entry);
        }
    }

    pub(super) fn register_standalone(&self, entry: &ObjectEntry) {
        if let Some(exp) = entry.meta.standalone_expires_at_ms {
            self.standalone
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((exp, entry.meta.object_id, entry.reaper_key));
        }
    }

    /// `entry` has left the catalog: drop it from the registry and refuse it from now on, so an
    /// operation that still holds it cannot put it back.
    pub(super) fn retire(&self, entry: &ObjectEntry) {
        if let Some(exp) = entry.meta.standalone_expires_at_ms {
            self.standalone
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(exp, entry.meta.object_id, entry.reaper_key));
        }
        match entry.meta.kind {
            ObjectKind::Ring | ObjectKind::Dict => {
                Self::remove_in(&self.local, entry, REAPER_RETIRED);
            }
            ObjectKind::Queue | ObjectKind::Lock | ObjectKind::RLock | ObjectKind::RWLock => {
                Self::remove_in(&self.leader, entry, REAPER_RETIRED);
            }
            ObjectKind::Future | ObjectKind::Counter => {}
        }
    }

    fn snapshot_active(map_mu: &Mutex<ReaperMap>) -> Vec<Arc<ObjectEntry>> {
        let mut g = map_mu.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(g.len());
        g.retain(|_, weak| {
            if let Some(arc) = weak.upgrade() {
                out.push(arc);
                true
            } else {
                false
            }
        });
        if g.is_empty() && g.capacity() > 1024 {
            g.shrink_to(0);
        }
        out
    }

    fn snapshot_local(&self) -> Vec<Arc<ObjectEntry>> {
        Self::snapshot_active(&self.local)
    }

    fn snapshot_leader(&self) -> Vec<Arc<ObjectEntry>> {
        Self::snapshot_active(&self.leader)
    }

    fn pop_expired_standalone(&self, now_ms: u64) -> Vec<(u64, u64)> {
        let mut g = self.standalone.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while let Some(&(exp, oid, key)) = g.first() {
            if exp > now_ms {
                break;
            }
            g.pop_first();
            out.push((oid, key));
        }
        out
    }

    /// A snapshot restore replaced the catalog: retire every entry it replaced and install the
    /// registry built from the restored ones.
    pub(super) fn replace_all(
        &self,
        replaced: &[Arc<ObjectEntry>],
        new_local: ReaperMap,
        new_leader: ReaperMap,
        new_standalone: BTreeSet<(u64, u64, u64)>,
    ) {
        let mut local = self.local.lock().unwrap_or_else(|e| e.into_inner());
        let mut leader = self.leader.lock().unwrap_or_else(|e| e.into_inner());
        let mut standalone = self.standalone.lock().unwrap_or_else(|e| e.into_inner());
        for old in replaced {
            old.reaper_state.store(REAPER_RETIRED, Ordering::Release);
        }
        *local = new_local;
        *leader = new_leader;
        *standalone = new_standalone;
    }
}

impl DataService {
    /// Periodic maintenance tick: expire local async ring waiters, run automatic Raft log
    /// compaction (leaders and followers), plus leader-only session + ephemeral object expiry,
    /// queue visibility timeouts, and lock TTL leases.
    pub fn tick_reaper(&self) {
        self.apply_queues.poll();
        // Reap local async ring long-poll waiters and idle derived dict scan indexes on every
        // node regardless of Raft leadership: `FLAG_STALE_OK` `RingFetch` / `DictScan` calls run
        // on followers too, and both touch only node-local derived state (no WAL writes).
        let mut expiring_dicts: Vec<Arc<ObjectEntry>> = Vec::new();
        let local_entries = self.reaper.snapshot_local();
        if !local_entries.is_empty() {
            let mut now_inst: Option<Instant> = None;
            let mut now_ms_local: Option<u64> = None;
            let idle_ms = self.cfg.dict_scan_index_idle_ms;
            self.reaper
                .visit_count
                .fetch_add(local_entries.len() as u64, Ordering::Relaxed);
            for entry in local_entries {
                match &entry.body {
                    PrimitiveBody::Ring(r) => {
                        let now = *now_inst.get_or_insert_with(Instant::now);
                        if !r.reap_async_waiters_check(now) {
                            self.reaper.unregister_local_if_idle(&entry);
                        }
                    }
                    PrimitiveBody::Dict(d) => {
                        let now_ms = *now_ms_local.get_or_insert_with(|| self.clock.now_unix_ms());
                        d.drop_index_if_idle(now_ms, idle_ms);
                        d.drop_change_log_if_idle(now_ms, idle_ms);
                        if d.has_expiring_entries() {
                            expiring_dicts.push(entry);
                        } else if !d.has_scan_index() && !d.has_change_log() {
                            self.reaper.unregister_local_if_idle(&entry);
                        }
                    }
                    _ => {
                        self.reaper.unregister_local_if_idle(&entry);
                    }
                }
            }
        }

        // Automatic Raft log compaction runs on BOTH leaders and followers before the
        // leader-only session/TTL reaping gate, without holding any DataService object or
        // catalog locks.
        self.maybe_compact_raft_log();

        // Only a Raft leader that has synced its term reaps replicated state: until then its
        // local session expiries and object set may predate committed heartbeats.
        let term = if !self.log.is_replicated() {
            0
        } else if !self.log.is_leader() {
            return;
        } else if let Ok(term) = self.ensure_leader_synced() {
            term
        } else {
            return;
        };
        let mut ctx = RequestCtx::with_admitted_term(term);
        let now_ms = self.clock.now_unix_ms();

        // 1. Reap expired sessions and their ephemeral objects.
        let expired = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expired_ids(now_ms);
        for sid in expired {
            let _ = self.expire_session_if_due(&mut ctx, sid, now_ms);
        }

        // 2. Reap expired standalone ephemeral objects (`standalone_expires_at_ms <= now_ms`)
        //    before ticking leader bodies so expired standalone queues/locks are not ticked.
        let expired_standalone = self.reaper.pop_expired_standalone(now_ms);
        for (oid, key) in expired_standalone {
            let Ok(entry) = self.lookup_object_unchecked(oid) else {
                continue;
            };
            if entry.reaper_key != key {
                continue;
            }
            self.reaper.visit_count.fetch_add(1, Ordering::Relaxed);
            if self.persist_delete_if_logged(&mut ctx, &entry).is_err() {
                // A predecessor can outlast this tick's gate wait. Keep the expiry for retry
                // only if this exact entry is still in the catalog.
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                if cat.by_id.get(&oid).is_some_and(|e| Arc::ptr_eq(e, &entry)) {
                    self.reaper.register_standalone(&entry);
                }
                continue;
            }
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            if cat.by_id.get(&oid).is_some_and(|e| Arc::ptr_eq(e, &entry)) {
                entry.retire_deleted();
                cat.by_id.remove(&oid);
                self.reaper.retire(&entry);
                drop(cat);
                entry.close_and_wake();
            }
        }

        // 3. Tick registered queues and locks without holding the catalog or registry lock.
        let leader_entries = self.reaper.snapshot_leader();
        if !leader_entries.is_empty() {
            self.reaper
                .visit_count
                .fetch_add(leader_entries.len() as u64, Ordering::Relaxed);
            for entry in leader_entries {
                match &entry.body {
                    PrimitiveBody::Queue(q) => {
                        let (_, mut still_needs, has_pending_expired) = q.tick_and_check(now_ms);
                        if has_pending_expired {
                            self.flush_queue_expired_seqs(&mut ctx, &entry, q);
                            still_needs = q.needs_tick();
                        }
                        if !still_needs {
                            self.reaper.unregister_leader_if_idle(&entry);
                        }
                    }
                    PrimitiveBody::Lock(l) => {
                        let (_, still_needs) = l.tick_and_check(now_ms);
                        if !still_needs {
                            self.reaper.unregister_leader_if_idle(&entry);
                        }
                    }
                    _ => {
                        self.reaper.unregister_leader_if_idle(&entry);
                    }
                }
            }
        }

        // 4. Proactively reap expired Dict entries on standalone / Raft leader so expired keys
        //    and their spilled blobs are reclaimed even without new writes.
        for entry in expiring_dicts {
            if entry.is_remote_global(&self.cfg.region_name) {
                continue;
            }
            let PrimitiveBody::Dict(ref d) = entry.body else {
                continue;
            };
            self.reap_expired_dict_entries(&mut ctx, &entry, d, now_ms);
            if !d.has_scan_index() && !d.has_change_log() && !d.has_expiring_entries() {
                self.reaper.unregister_local_if_idle(&entry);
            }
        }
    }

    fn reap_expired_dict_entries(
        &self,
        ctx: &mut RequestCtx,
        entry: &Arc<ObjectEntry>,
        dict: &DictObject,
        now_ms: u64,
    ) {
        const REAP_BATCH: u32 = 256;
        const MAX_BATCHES_PER_TICK: usize = 16;

        for _ in 0..MAX_BATCHES_PER_TICK {
            if dict.expired_keys_batch(now_ms, 1).is_empty() {
                break;
            }
            let durable = self.log.is_replicated()
                || entry.meta.durable_default
                || entry.logged_in_wal_fast.load(Ordering::Acquire);
            let swept = if durable {
                let mut w = BinWriter::with_capacity(21);
                w.write_u8(WAL_CMD_DICT_SWEEP_EXPIRED);
                w.write_u64(entry.meta.object_id);
                w.write_u64(now_ms);
                w.write_u32(REAP_BATCH);
                let entry_clone = Arc::clone(entry);
                match self.commit_ordered_durable(ctx, entry, w.as_slice(), move || {
                    let PrimitiveBody::Dict(ref d) = entry_clone.body else {
                        unreachable!();
                    };
                    d.sweep_expired_batch(now_ms, REAP_BATCH)
                }) {
                    Ok((swept, _)) => swept,
                    Err(_) => break,
                }
            } else {
                dict.sweep_expired_batch(now_ms, REAP_BATCH).0
            };
            if swept < REAP_BATCH {
                break;
            }
        }
    }

    /// Cumulative number of objects visited by [`Self::tick_reaper`] (local + leader body ticks
    /// plus expired standalone object removals). Intended for idle-tick tests.
    #[doc(hidden)]
    pub fn reaper_visit_count(&self) -> u64 {
        self.reaper.visit_count.load(Ordering::Relaxed)
    }

    /// Compare what a full-catalog pass would need to tick against [`ReaperRegistry`], and each
    /// entry's registered state against its presence there. Intended for invariant tests, which
    /// call it with no operation in flight.
    #[doc(hidden)]
    pub fn reaper_verify_coverage(&self) -> ReaperCoverageReport {
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        let needs: Vec<(&Arc<ObjectEntry>, bool, bool)> = cat
            .by_id
            .values()
            .map(|e| (e, e.needs_local_tick(), e.needs_leader_tick()))
            .collect();
        let local_g = self.reaper.local.lock().unwrap_or_else(|e| e.into_inner());
        let leader_g = self.reaper.leader.lock().unwrap_or_else(|e| e.into_inner());
        let standalone_g = self
            .reaper
            .standalone
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let mut rep = ReaperCoverageReport {
            registered_local: local_g.len(),
            registered_leader: leader_g.len(),
            registered_standalone: standalone_g.len(),
            ..ReaperCoverageReport::default()
        };
        for (entry, needs_local, needs_leader) in needs {
            let oid = entry.meta.object_id;
            let in_local = local_g.contains_key(&entry.reaper_key);
            let in_leader = leader_g.contains_key(&entry.reaper_key);
            if needs_local {
                rep.full_scan_local += 1;
                if !in_local {
                    rep.missing_local.push(oid);
                }
            }
            if needs_leader {
                rep.full_scan_leader += 1;
                if !in_leader {
                    rep.missing_leader.push(oid);
                }
            }
            if let Some(exp) = entry.meta.standalone_expires_at_ms {
                rep.full_scan_standalone += 1;
                if !standalone_g.contains(&(exp, oid, entry.reaper_key)) {
                    rep.missing_standalone.push((exp, oid));
                }
            }
            if entry.reaper_registered() != (in_local || in_leader) {
                rep.inconsistent.push(oid);
            }
        }
        rep
    }
}
