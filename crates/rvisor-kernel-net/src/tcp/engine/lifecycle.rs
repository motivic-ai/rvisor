use super::*;

impl TcpEngine {
    /// Snapshot entire TCP engine (control sockets + all shard full columns + zero-copy CoW extents),
    /// recording the latest observed monotonic clock across shards as `clock_base_us`.
    pub fn snapshot_full(&self) -> TcpEngineSnapshot {
        self.snapshot_full_inner(None)
    }

    /// Snapshot entire TCP engine at explicit source monotonic clock `now_us` (microseconds).
    pub fn snapshot_full_at(&self, now_us: u64) -> TcpEngineSnapshot {
        self.snapshot_full_inner(Some(now_us))
    }

    pub(super) fn snapshot_full_inner(&self, explicit_now_us: Option<u64>) -> TcpEngineSnapshot {
        let ctrl = self.control.read().unwrap();
        let mut control_sockets: Vec<ControlSocketState> = ctrl.sockets.values().cloned().collect();
        control_sockets.sort_by_key(|s| s.id);
        let next_control_id = ctrl.next_id;
        let ephemeral_cursor = ctrl.ephemeral_cursor;
        let port_range = ctrl.port_range;
        drop(ctrl);

        let mut shards = Vec::with_capacity(self.shards.len());
        let mut schema_version = NetSchemaVersion::V1;
        let mut v3_activated = false;
        let mut max_observed_us: Option<u64> = explicit_now_us;
        for i in 0..self.shards.len() {
            let mut s = self.lock_shard(i);
            schema_version = s.schema_version;
            v3_activated = s.v3_activated;
            let mut ss = s.snapshot_full();
            if let Some(obs) = ss.clock_base_us {
                max_observed_us = Some(max_observed_us.map_or(obs, |prev| prev.max(obs)));
            }
            if let Some(now) = explicit_now_us {
                ss.clock_base_us = Some(ss.clock_base_us.map_or(now, |obs| obs.max(now)));
            }
            shards.push(ss);
        }

        TcpEngineSnapshot {
            num_shards: self.shards.len(),
            schema_version,
            v3_activated,
            sandbox_epoch: self.sandbox_epoch.load(Ordering::Acquire),
            clock_base_us: max_observed_us,
            next_control_id,
            ephemeral_cursor,
            port_range,
            control_sockets,
            shards,
        }
    }

    /// Reconstruct a [`TcpEngine`] from a [`TcpEngineSnapshot`] (same-host clock base).
    pub fn restore_from_snapshot(
        snap: &TcpEngineSnapshot,
        config: TcpConfig,
    ) -> Result<Self, SnapshotError> {
        Self::restore_from_snapshot_at(snap, config, None)
    }

    /// Reconstruct a [`TcpEngine`] from a [`TcpEngineSnapshot`], rebasing RFC 7323 TSval
    /// offsets, RACK/CUBIC timestamps, and active timer deadlines onto `dst_now_us` when both
    /// `snap.clock_base_us` (or per-shard `clock_base_us`) and `dst_now_us` are present.
    pub fn restore_from_snapshot_at(
        snap: &TcpEngineSnapshot,
        config: TcpConfig,
        dst_now_us: Option<u64>,
    ) -> Result<Self, SnapshotError> {
        if !snap.num_shards.is_power_of_two() || snap.shards.len() != snap.num_shards {
            return Err(SnapshotError::InvalidData(
                "invalid shard count in snapshot",
            ));
        }
        let timer_armed = std::sync::Arc::new(AtomicU64::new(u64::MAX));
        let mut shards = Vec::with_capacity(snap.num_shards);
        let mut shard_active = Vec::with_capacity(snap.num_shards);
        for ss in &snap.shards {
            let mut shard =
                TcpShard::restore_from_snapshot_at(ss, config, snap.clock_base_us, dst_now_us)?;
            let shard_earliest = shard.timer_armed.load(Ordering::Acquire);
            if shard_earliest < u64::MAX {
                timer_armed.fetch_min(shard_earliest, Ordering::SeqCst);
            }
            shard.timer_armed = std::sync::Arc::clone(&timer_armed);
            let active = shard.live_count() > 0;
            shards.push(CacheAligned::new(Mutex::new(shard)));
            shard_active.push(AtomicBool::new(active));
        }

        let mut ctrl = ControlTable::new(snap.port_range);
        ctrl.next_id = snap.next_control_id;
        ctrl.ephemeral_cursor = snap.ephemeral_cursor;
        for s in &snap.control_sockets {
            if s.bound_port != 0
                && let Some(ip) = s.bound_ip
            {
                ctrl.bound_ports
                    .entry((ip.version, ip.bytes, s.bound_port))
                    .or_default()
                    .push(s.id);
            }
            ctrl.sockets.insert(s.id, s.clone());
        }

        Ok(Self {
            shards,
            shard_active,
            shard_mask: snap.num_shards - 1,
            control: RwLock::new(ctrl),
            config,
            syn_cookie_secret: SynCookieSecret::default(),
            sandbox_epoch: AtomicU64::new(snap.sandbox_epoch),
            passive_attempts: AtomicU64::new(0),
            passive_failed_attempts: AtomicU64::new(0),
            listen_drops: AtomicU64::new(0),
            syn_cookies_sent: AtomicU64::new(0),
            syn_cookies_accepted: AtomicU64::new(0),
            syn_cookies_rejected: AtomicU64::new(0),
            somaxconn: AtomicU32::new(4096),
            timer_armed,
        })
    }

    /// Hazard B:F5.4 clone reset: bumps `sandbox_epoch`, eagerly resets every inherited
    /// non-listening TCP connection with `ECONNRESET` + `EPOLLERR | EPOLLHUP` wakes,
    /// while preserving all listening sockets intact!
    pub fn on_clone(&self, new_epoch: SandboxEpoch) -> (usize, DeferredActions) {
        self.sandbox_epoch.store(new_epoch.raw(), Ordering::Release);
        let mut actions = DeferredActions::new();
        let mut reset_total = 0usize;

        for i in 0..self.shards.len() {
            reset_total += self
                .lock_shard(i)
                .reset_inherited_for_clone(new_epoch, &mut actions);
        }

        // Preserve listening sockets, clear any half-open/queued inherited child connections,
        // update their sandbox_epoch to `new_epoch`, and ALSO emit wakes for promoted
        // `Control(id)` handles whose underlying `ConnHandle` was reset (Hazard B:F5.4:
        // tasks that registered a non-blocking socket in epoll before `connect()`).
        let mut ctrl = self.control.write().unwrap();
        for s in ctrl.sockets.values_mut() {
            if s.listening {
                s.accept_queue.clear();
                s.syn_children.clear();
                s.sandbox_epoch = new_epoch.raw();
            } else if let Some(h) = s.promoted
                && actions.wakes.iter().any(|w| w.token == h.wait_token())
            {
                actions.push_wake(
                    TcpSocketId::Control(s.id).wait_token(),
                    Readiness::ERR | Readiness::HUP | Readiness::IN | Readiness::OUT,
                );
            }
        }
        (reset_total, actions)
    }

    /// M8 Step 1 (`V1 -> V2`): O(1) zero-default column upgrade across all shards.
    pub fn upgrade_v1_to_v2(&self) -> Result<(), Errno> {
        for i in 0..self.shards.len() {
            self.lock_shard(i).upgrade_v1_to_v2()?;
        }
        Ok(())
    }

    /// M8 Step 2 (`V2 -> V3`): Add-then-switch 64-bit ns RTT column migration across all shards.
    pub fn upgrade_v2_to_v3(&self) -> Result<usize, Errno> {
        let mut migrated = 0;
        for i in 0..self.shards.len() {
            migrated += self.lock_shard(i).upgrade_v2_to_v3()?;
        }
        Ok(migrated)
    }

    pub fn activate_v3(&self) -> Result<(), Errno> {
        for i in 0..self.shards.len() {
            self.lock_shard(i).activate_v3()?;
        }
        Ok(())
    }

    /// M8 Pre-activation canary rollback (`V3 -> V2`).
    pub fn rollback_v3_to_v2(&self) -> Result<(), Errno> {
        for i in 0..self.shards.len() {
            self.lock_shard(i).rollback_v3_to_v2()?;
        }
        Ok(())
    }

    pub fn schema_version(&self) -> (NetSchemaVersion, bool) {
        let s = self.lock_shard(0);
        (s.schema_version, s.v3_activated)
    }
}
