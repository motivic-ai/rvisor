use super::*;

/// Rebase an armed future deadline (`0` = disarmed) from `src_now_us` onto `dst_now_us`.
/// Already-expired deadlines clamp to `dst_now_us.max(1)` so they fire immediately without
/// underflowing or becoming `0` (disarmed).
#[inline]
fn rebase_deadline(deadline_us: u64, src_now_us: u64, dst_now_us: u64) -> u64 {
    if deadline_us == 0 {
        return 0;
    }
    let delta = (dst_now_us as i128) - (src_now_us as i128);
    let shifted = (deadline_us as i128) + delta;
    let floor = dst_now_us.max(1) as i128;
    if shifted <= floor {
        floor as u64
    } else if shifted >= u64::MAX as i128 {
        u64::MAX
    } else {
        shifted as u64
    }
}

/// Rebase a recorded past timestamp (`0` = unset) from `src_now_us` onto `dst_now_us`.
/// Clamps to `[1, u64::MAX]` so a recorded timestamp never underflows to `0` (unset).
#[inline]
fn rebase_past_timestamp(ts_us: u64, src_now_us: u64, dst_now_us: u64) -> u64 {
    if ts_us == 0 {
        return 0;
    }
    let delta = (dst_now_us as i128) - (src_now_us as i128);
    let shifted = (ts_us as i128) + delta;
    shifted.clamp(1, u64::MAX as i128) as u64
}

/// Rebase RFC 7323 `ts_offset` so `((dst_now_us / 1000) + new_offset) == ((src_now_us / 1000) + old_offset)`.
#[inline]
fn rebase_ts_offset(ts_offset: u32, src_now_us: u64, dst_now_us: u64) -> u32 {
    ts_offset
        .wrapping_add((src_now_us / 1_000) as u32)
        .wrapping_sub((dst_now_us / 1_000) as u32)
}

impl TcpShard {
    // ========================================================================
    // T8 Snapshots, Restore, Clone Reset (Hazard B:F5.4) & M8 Schema Upgrades
    // ========================================================================

    pub fn clear_all_dirty(&mut self) {
        self.headers.clear_dirty_bits();
        self.tuples.clear_dirty_bits();
        self.hot.clear_dirty_bits();
        self.sack_cubic_rack.clear_dirty_bits();
        self.buf_meta.clear_dirty_bits();
        self.timers.clear_dirty_bits();
        self.opts.clear_dirty_bits();
        self.stats.clear_dirty_bits();
        if let Some(v2) = &mut self.ecn_v2 {
            v2.clear_dirty_bits();
        }
        if let Some(v3) = &mut self.rtt_ns_v3 {
            v3.clear_dirty_bits();
        }
    }

    pub fn mark_all_dirty(&mut self) {
        self.headers.mark_all_dirty();
        self.tuples.mark_all_dirty();
        self.hot.mark_all_dirty();
        self.sack_cubic_rack.mark_all_dirty();
        self.buf_meta.mark_all_dirty();
        self.timers.mark_all_dirty();
        self.opts.mark_all_dirty();
        self.stats.mark_all_dirty();
        if let Some(v2) = &mut self.ecn_v2 {
            v2.mark_all_dirty();
        }
        if let Some(v3) = &mut self.rtt_ns_v3 {
            v3.mark_all_dirty();
        }
    }

    /// Touch `count` hot rows (stride `stride`) for reproducible snapshot-pause benchmarking.
    pub fn touch_hot_rows(&mut self, count: usize, stride: usize) {
        let total = self.next_slot as usize;
        if total == 0 {
            return;
        }
        for i in 0..count {
            let idx = (i * stride) % total;
            let row = self.hot.row_bytes_mut(idx);
            let cur = u32::from_le_bytes(row[4..8].try_into().unwrap());
            row[4..8].copy_from_slice(&cur.wrapping_add(1460).to_le_bytes());
        }
    }

    /// Incremental dirty-page stop-the-world snapshot (copies ONLY dirty 4 KiB pages + CoW extent refs).
    pub fn snapshot_dirty(&mut self, out: &mut ShardSnapshot) {
        out.shard_id = self.shard_id;
        out.schema_version = self.schema_version;
        out.v3_activated = self.v3_activated;
        out.clock_base_us = (self.last_clock_us > 0).then_some(self.last_clock_us);
        out.live_connections = self.live_count;
        out.next_slot = self.next_slot;
        out.isn_counter = self.isn_counter;

        let mut pages = 0usize;
        pages += self.headers.snapshot_dirty_pages(&mut out.headers);
        pages += self.tuples.snapshot_dirty_pages(&mut out.tuples);
        pages += self.hot.snapshot_dirty_pages(&mut out.hot);
        pages += self
            .sack_cubic_rack
            .snapshot_dirty_pages(&mut out.sack_cubic_rack);
        pages += self.buf_meta.snapshot_dirty_pages(&mut out.buf_meta);
        pages += self.timers.snapshot_dirty_pages(&mut out.timers);
        pages += self.opts.snapshot_dirty_pages(&mut out.opts);
        pages += self.stats.snapshot_dirty_pages(&mut out.stats);

        if let Some(v2) = &mut self.ecn_v2 {
            let mut d = DirtyColumnPages::default();
            pages += v2.snapshot_dirty_pages(&mut d);
            out.ecn_v2 = Some(d);
        } else {
            out.ecn_v2 = None;
        }
        if let Some(v3) = &mut self.rtt_ns_v3 {
            let mut d = DirtyColumnPages::default();
            pages += v3.snapshot_dirty_pages(&mut d);
            out.rtt_ns_v3 = Some(d);
        } else {
            out.rtt_ns_v3 = None;
        }

        out.dirty_pages_total = pages;
        out.dirty_bytes_copied = pages * crate::buf::PAGE_SIZE;
        self.capture_extents_cow(out);
    }

    /// Full stop-the-world snapshot (all live column pages + CoW extent handles + OOO queues).
    pub fn snapshot_full(&mut self) -> ShardSnapshot {
        let headers = self.headers.snapshot_all_pages();
        let tuples = self.tuples.snapshot_all_pages();
        let hot = self.hot.snapshot_all_pages();
        let sack_cubic_rack = self.sack_cubic_rack.snapshot_all_pages();
        let buf_meta = self.buf_meta.snapshot_all_pages();
        let timers = self.timers.snapshot_all_pages();
        let opts = self.opts.snapshot_all_pages();
        let stats = self.stats.snapshot_all_pages();
        let ecn_v2 = self.ecn_v2.as_ref().map(|c| c.snapshot_all_pages());
        let rtt_ns_v3 = self.rtt_ns_v3.as_ref().map(|c| c.snapshot_all_pages());

        let mut pages = headers.page_indices.len()
            + tuples.page_indices.len()
            + hot.page_indices.len()
            + sack_cubic_rack.page_indices.len()
            + buf_meta.page_indices.len()
            + timers.page_indices.len()
            + opts.page_indices.len()
            + stats.page_indices.len();
        if let Some(d) = &ecn_v2 {
            pages += d.page_indices.len();
        }
        if let Some(d) = &rtt_ns_v3 {
            pages += d.page_indices.len();
        }

        let mut out = ShardSnapshot {
            shard_id: self.shard_id,
            schema_version: self.schema_version,
            v3_activated: self.v3_activated,
            clock_base_us: (self.last_clock_us > 0).then_some(self.last_clock_us),
            live_connections: self.live_count,
            next_slot: self.next_slot,
            isn_counter: self.isn_counter,
            dirty_pages_total: pages,
            dirty_bytes_copied: pages * crate::buf::PAGE_SIZE,
            headers,
            tuples,
            hot,
            sack_cubic_rack,
            buf_meta,
            timers,
            opts,
            stats,
            ecn_v2,
            rtt_ns_v3,
            extent_refs_snapshotted: 0,
            rx_snapshots: Vec::new(),
            tx_snapshots: Vec::new(),
            ooo_snapshots: Vec::new(),
        };
        self.capture_extents_cow(&mut out);
        out
    }

    pub(super) fn capture_extents_cow(&mut self, out: &mut ShardSnapshot) {
        out.rx_snapshots.clear();
        out.tx_snapshots.clear();
        out.ooo_snapshots.clear();
        let mut extent_refs = 0usize;
        let mut still_active = Vec::with_capacity(self.non_empty_bufs.len());
        for &slot in &self.non_empty_bufs {
            let idx = slot as usize;
            let mut has_data = false;
            if !self.rx_bufs[idx].is_empty() {
                let s = self.rx_bufs[idx].snapshot_cow();
                extent_refs += s.extents.len();
                out.rx_snapshots.push((slot, s));
                has_data = true;
            }
            if !self.tx_bufs[idx].is_empty() {
                let s = self.tx_bufs[idx].snapshot_cow();
                extent_refs += s.extents.len();
                out.tx_snapshots.push((slot, s));
                has_data = true;
            }
            if has_data {
                still_active.push(slot);
            } else {
                self.buf_tracked[idx] = false;
            }
        }
        self.non_empty_bufs = still_active;
        out.extent_refs_snapshotted = extent_refs;

        // Also capture any non-empty OOO queues (rare, only active during packet loss).
        for idx in 0..(self.next_slot as usize) {
            if (self.read_generation(idx) & 1) == 0 || self.aux[idx].ooo.is_empty() {
                continue;
            }
            // Extract OOO segments non-destructively via clone.
            let mut cloned = self.aux[idx].ooo.clone();
            let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let mut segs = Vec::new();
            let mut cursor = hot.rcv_nxt;
            // Pop all segments in order by advancing cursor to each segment.
            while !cloned.is_empty() {
                let popped = cloned.pop_contiguous(cursor);
                if !popped.is_empty() {
                    for s in popped {
                        cursor = s.seq.wrapping_add(s.data.len() as u32);
                        segs.push((s.seq, s.data, s.has_fin));
                    }
                } else {
                    break;
                }
            }
            if !segs.is_empty() {
                out.ooo_snapshots.push((idx as u32, segs));
            }
        }
    }

    /// Reconstruct a live [`TcpShard`] from a full [`ShardSnapshot`], rebuilding
    /// transient `FlowMap`, active timer indices, and CoW extent rings from frozen columns.
    ///
    /// Preserves timestamps and deadlines verbatim (same-host clock base). For cross-host
    /// restore across differing monotonic clocks, use [`Self::restore_from_snapshot_at`].
    pub fn restore_from_snapshot(
        snap: &ShardSnapshot,
        config: TcpConfig,
    ) -> Result<Self, SnapshotError> {
        Self::restore_from_snapshot_at(snap, config, None, None)
    }

    /// Reconstruct a live [`TcpShard`] from a full [`ShardSnapshot`], rebasing RFC 7323
    /// `ts_offset`, `AuxConnState::tsval_clock_us`, RACK/CUBIC timestamps, and active timer
    /// deadlines from `src_clock_us.or(snap.clock_base_us)` onto `dst_now_us` when both are
    /// present. Legacy snapshots with no recorded clock base restore without rebasing.
    pub fn restore_from_snapshot_at(
        snap: &ShardSnapshot,
        config: TcpConfig,
        src_clock_us: Option<u64>,
        dst_now_us: Option<u64>,
    ) -> Result<Self, SnapshotError> {
        let headers = ColumnStore::restore_from_pages(&snap.headers)?;
        let tuples = ColumnStore::restore_from_pages(&snap.tuples)?;
        let mut hot = ColumnStore::restore_from_pages(&snap.hot)?;
        let mut sack_cubic_rack = ColumnStore::restore_from_pages(&snap.sack_cubic_rack)?;
        let buf_meta = ColumnStore::restore_from_pages(&snap.buf_meta)?;
        let mut timers = ColumnStore::restore_from_pages(&snap.timers)?;
        let mut opts = ColumnStore::restore_from_pages(&snap.opts)?;
        let stats = ColumnStore::restore_from_pages(&snap.stats)?;
        let ecn_v2 = match &snap.ecn_v2 {
            Some(d) => Some(ColumnStore::restore_from_pages(d)?),
            None => None,
        };
        let rtt_ns_v3 = match &snap.rtt_ns_v3 {
            Some(d) => Some(ColumnStore::restore_from_pages(d)?),
            None => None,
        };

        let rebase_pair = match (src_clock_us.or(snap.clock_base_us), dst_now_us) {
            (Some(src), Some(dst)) => Some((src, dst)),
            _ => None,
        };

        let n = snap.next_slot as usize;
        let mut rx_bufs = Vec::with_capacity(n);
        let mut tx_bufs = Vec::with_capacity(n);
        let mut aux = Vec::with_capacity(n);
        let mut buf_tracked = vec![false; n];
        let mut non_empty_bufs = Vec::new();
        let tx_queued = vec![false; n];
        let mut timer_tracked = vec![false; n];
        let mut timer_active = Vec::new();
        let mut flow_map = FlowMap::with_capacity((snap.live_connections * 2).max(64));
        let mut local_ports: HashMap<u16, Vec<u32>> = HashMap::new();
        let mut free_list = Vec::new();
        let mut live_count = 0usize;
        let mut earliest_armed = u64::MAX;

        for (idx, tracked) in timer_tracked.iter_mut().enumerate().take(n) {
            let meta = BufMetaRow::decode(buf_meta.row_bytes(idx));
            rx_bufs.push(ExtentRingBuf::new(meta.rx_cap.max(4096) as usize));
            tx_bufs.push(ExtentRingBuf::new(meta.tx_cap.max(4096) as usize));

            let slot_gen = u32::from_le_bytes(headers.row_bytes(idx).try_into().unwrap());
            let mut a = AuxConnState::default();
            if (slot_gen & 1) == 1 {
                live_count += 1;
                let h = ConnHandle::new(snap.shard_id, idx as u32, slot_gen);
                let tuple = ConnTupleRow::decode(tuples.row_bytes(idx));
                let mut hot_row = TcpHotRow::decode(hot.row_bytes(idx));
                let mut warm_row = SackCubicRackRow::decode(sack_cubic_rack.row_bytes(idx));
                let mut t_row = TimersRow::decode(timers.row_bytes(idx));
                let mut opts_row = TcpOptsRow::decode(opts.row_bytes(idx));

                if let Some((src_now, dst_now)) = rebase_pair {
                    // 1. Rebase RFC 7323 TSval offset and monotonic TSval floor.
                    hot_row.ts_offset = rebase_ts_offset(hot_row.ts_offset, src_now, dst_now);
                    hot_row.encode(hot.row_bytes_mut(idx));
                    a.tsval_clock_us = dst_now;

                    // 2. Rebase all active timer deadlines and past activity timestamps.
                    t_row.rto_deadline_us =
                        rebase_deadline(t_row.rto_deadline_us, src_now, dst_now);
                    t_row.delack_deadline_us =
                        rebase_deadline(t_row.delack_deadline_us, src_now, dst_now);
                    t_row.persist_deadline_us =
                        rebase_deadline(t_row.persist_deadline_us, src_now, dst_now);
                    t_row.keepalive_deadline_us =
                        rebase_deadline(t_row.keepalive_deadline_us, src_now, dst_now);
                    t_row.timewait_deadline_us =
                        rebase_deadline(t_row.timewait_deadline_us, src_now, dst_now);
                    t_row.tlp_deadline_us =
                        rebase_deadline(t_row.tlp_deadline_us, src_now, dst_now);
                    t_row.user_timeout_start_us =
                        rebase_past_timestamp(t_row.user_timeout_start_us, src_now, dst_now);
                    t_row.last_activity_us =
                        rebase_past_timestamp(t_row.last_activity_us, src_now, dst_now);
                    t_row.encode(timers.row_bytes_mut(idx));

                    // 3. Rebase RACK and CUBIC timestamps so post-restore loss detection and
                    //    congestion-avoidance epochs remain monotonic on the destination host.
                    let orig_warm = warm_row;
                    warm_row.rack_xmit_ts_us =
                        rebase_past_timestamp(warm_row.rack_xmit_ts_us, src_now, dst_now);
                    warm_row.cubic_epoch_start_us =
                        rebase_past_timestamp(warm_row.cubic_epoch_start_us, src_now, dst_now);
                    if warm_row != orig_warm {
                        warm_row.encode(sack_cubic_rack.row_bytes_mut(idx));
                    }
                    if warm_row.rack_xmit_ts_us > 0 {
                        a.sent.set_last_xmit_us(warm_row.rack_xmit_ts_us);
                    }

                    // 4. Restart truncated-u32 receive autotuning RTT window cleanly on dst clock.
                    if opts_row.rcv_auto_start_us != 0 {
                        opts_row.rcv_auto_start_us = 0;
                        opts_row.rcv_auto_bytes = 0;
                        opts_row.encode(opts.row_bytes_mut(idx));
                    }
                }

                let eff_mss = tuple.local_mss.min(tuple.remote_mss).max(536) as u32;
                a.scoreboard = SackScoreboard::restore_from_top4(
                    eff_mss,
                    warm_row.snd_scoreboard,
                    warm_row.snd_scoreboard_count,
                );
                // TS.Recent's age is not in the snapshot; PAWS ages it from the last ACK instead.
                a.last_ts_update_us = t_row.last_activity_us;

                if hot_row.tcp_state() != TcpState::Closed
                    && tuple.local_port != 0
                    && tuple.remote_port != 0
                {
                    flow_map.insert(
                        FlowKey {
                            ip_version: tuple.ip_version,
                            local_port: tuple.local_port,
                            remote_port: tuple.remote_port,
                            local_ip: tuple.local_ip,
                            remote_ip: tuple.remote_ip,
                        },
                        h,
                    );
                    local_ports
                        .entry(tuple.local_port)
                        .or_default()
                        .push(idx as u32);
                }

                let ut_deadline = user_timeout_deadline_us(&t_row, &opts_row);
                let slot_earliest = match (
                    t_row.earliest_deadline(),
                    (ut_deadline > 0).then_some(ut_deadline),
                ) {
                    (Some(x), Some(y)) => Some(x.min(y)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                };
                if let Some(d) = slot_earliest {
                    *tracked = true;
                    timer_active.push(idx as u32);
                    earliest_armed = earliest_armed.min(d);
                }
            } else {
                free_list.push(idx as u32);
            }
            aux.push(a);
        }

        // Restore CoW extent rings without copying 4 KiB bytes!
        for (slot, rxs) in &snap.rx_snapshots {
            let idx = *slot as usize;
            if idx < n {
                rx_bufs[idx] = ExtentRingBuf::restore_cow(rxs);
                if !buf_tracked[idx] {
                    buf_tracked[idx] = true;
                    non_empty_bufs.push(*slot);
                }
            }
        }
        for (slot, txs) in &snap.tx_snapshots {
            let idx = *slot as usize;
            if idx < n {
                tx_bufs[idx] = ExtentRingBuf::restore_cow(txs);
                if !buf_tracked[idx] {
                    buf_tracked[idx] = true;
                    non_empty_bufs.push(*slot);
                }
            }
        }
        for (slot, segs) in &snap.ooo_snapshots {
            let idx = *slot as usize;
            if idx < n {
                let rcv_nxt = TcpHotRow::decode(hot.row_bytes(idx)).rcv_nxt;
                for (seq, data, has_fin) in segs {
                    aux[idx].ooo.insert(rcv_nxt, *seq, data, *has_fin);
                }
            }
        }

        Ok(Self {
            shard_id: snap.shard_id,
            config,
            schema_version: snap.schema_version,
            v3_activated: snap.v3_activated,
            headers,
            tuples,
            hot,
            sack_cubic_rack,
            buf_meta,
            timers,
            opts,
            stats,
            ecn_v2,
            rtt_ns_v3,
            rx_bufs,
            tx_bufs,
            aux,
            extent_pool: ExtentFreeList::default(),
            non_empty_bufs,
            buf_tracked,
            tx_pending: Vec::new(),
            tx_queued,
            timer_active,
            timer_tracked,
            timer_armed: Arc::new(AtomicU64::new(earliest_armed)),
            flow_map,
            local_ports,
            free_list,
            next_slot: snap.next_slot,
            live_count,
            isn_counter: snap.isn_counter,
            last_clock_us: dst_now_us
                .or(src_clock_us)
                .or(snap.clock_base_us)
                .unwrap_or(0),
            challenge_ack_epoch_sec: 0,
            challenge_ack_count_in_sec: 0,
            challenge_acks_sent: 0,
            challenge_acks_suppressed: 0,
            paws_drops: 0,
            segments_valid_in: 0,
            segments_invalid_in: 0,
            checksum_errors_in: 0,
            packets_processed: 0,
            recovery: RecoveryStats::default(),
            loss_trace: None,
        })
    }

    /// Hazard B:F5.4 clone reset: eagerly resets every inherited active/connecting/closing
    /// TCP connection in this shard with `ECONNRESET` and queues `EPOLLERR | EPOLLHUP`
    /// wake events onto `actions`.
    pub fn reset_inherited_for_clone(
        &mut self,
        new_epoch: SandboxEpoch,
        actions: &mut DeferredActions,
    ) -> usize {
        let mut reset_count = 0usize;
        for idx in 0..(self.next_slot as usize) {
            let slot_gen = self.read_generation(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let h = ConnHandle::new(self.shard_id, idx as u32, slot_gen);
            let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            if hot.tcp_state().is_active_for_clone_reset() && tuple.sandbox_epoch < new_epoch.raw()
            {
                let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
                let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
                self.rx_bufs[idx].clear(&mut self.extent_pool);
                meta.rx_len = 0;
                tuple.sandbox_epoch = new_epoch.raw();
                tuple.encode(self.tuples.row_bytes_mut(idx));
                self.abort_connection_locked(
                    h,
                    &tuple,
                    &mut hot,
                    &mut meta,
                    &mut timers,
                    Errno::ECONNRESET.0,
                    actions,
                );
                reset_count += 1;
            }
        }
        reset_count
    }

    // ========================================================================
    // M8 Chained Schema Upgrades & Pre-Activation Canary Rollback
    // ========================================================================

    /// M8 Step 1 (`V1 -> V2`): O(1) additive zero-default column (`ColEcnTelemetryV2`)
    /// without rewriting any existing pages!
    pub fn upgrade_v1_to_v2(&mut self) -> Result<(), Errno> {
        if self.schema_version != NetSchemaVersion::V1 {
            return Err(Errno::EINVAL);
        }
        self.ecn_v2 = Some(ColumnStore::new_zeroed_for_rows(self.next_slot as usize));
        self.schema_version = NetSchemaVersion::V2;
        Ok(())
    }

    /// M8 Step 2 (`V2 -> V3`): Add-then-switch layout migration allocating `ColRttNsV3`
    /// and widening 32-bit us RTTs to 64-bit ns while retaining V2 intact until activation!
    pub fn upgrade_v2_to_v3(&mut self) -> Result<usize, Errno> {
        if self.schema_version != NetSchemaVersion::V2 {
            return Err(Errno::EINVAL);
        }
        let n = self.next_slot as usize;
        let mut rtt_v3 = ColumnStore::<{ RttNsV3Row::SIZE }>::with_capacity(n.max(1));
        if n > 0 {
            rtt_v3.ensure_row(n - 1);
        }
        let mut migrated = 0usize;
        for idx in 0..n {
            if (self.read_generation(idx) & 1) == 0 {
                continue;
            }
            let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            let row = RttNsV3Row {
                srtt_ns: (hot.srtt_us as u64) * 1_000,
                rttvar_ns: (hot.rttvar_us as u64) * 1_000,
                min_rtt_ns: (warm.rack_min_rtt_us as u64) * 1_000,
                rto_ns: (hot.rto_us as u64) * 1_000,
            };
            row.encode(rtt_v3.row_bytes_mut(idx));
            migrated += 1;
        }
        self.rtt_ns_v3 = Some(rtt_v3);
        self.schema_version = NetSchemaVersion::V3;
        self.v3_activated = false;
        Ok(migrated)
    }

    /// Activate V3 authoritative reads (after canary validation succeeds).
    pub fn activate_v3(&mut self) -> Result<(), Errno> {
        if self.schema_version != NetSchemaVersion::V3 || self.rtt_ns_v3.is_none() {
            return Err(Errno::EINVAL);
        }
        self.v3_activated = true;
        Ok(())
    }

    /// Pre-activation canary rollback (`V3 -> V2`): drops V3 column while preserving 100% live V2 state!
    pub fn rollback_v3_to_v2(&mut self) -> Result<(), Errno> {
        if self.schema_version != NetSchemaVersion::V3 || self.v3_activated {
            return Err(Errno::EINVAL);
        }
        self.rtt_ns_v3 = None;
        self.schema_version = NetSchemaVersion::V2;
        Ok(())
    }

    pub fn read_v3_rtt_ns(&self, h: ConnHandle) -> Option<RttNsV3Row> {
        if !self.is_handle_live(h) {
            return None;
        }
        self.rtt_ns_v3
            .as_ref()
            .map(|c| RttNsV3Row::decode(c.row_bytes(h.index as usize)))
    }

    pub fn read_v2_ecn(&self, h: ConnHandle) -> Option<EcnTelemetryV2Row> {
        if !self.is_handle_live(h) {
            return None;
        }
        self.ecn_v2
            .as_ref()
            .map(|c| EcnTelemetryV2Row::decode(c.row_bytes(h.index as usize)))
    }
}
