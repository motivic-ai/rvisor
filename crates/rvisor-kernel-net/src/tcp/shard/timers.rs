use super::*;

/// Compute `TCP_USER_TIMEOUT` abort deadline in microseconds, or `0` if unarmed.
#[inline]
pub(super) fn user_timeout_deadline_us(timers: &TimersRow, opts: &TcpOptsRow) -> u64 {
    if opts.user_timeout_ms > 0 && timers.user_timeout_start_us > 0 {
        timers
            .user_timeout_start_us
            .saturating_add((opts.user_timeout_ms as u64) * 1_000)
    } else {
        0
    }
}

impl TcpShard {
    /// Poll all armed timers (RTO, Delayed ACK, Persist/Zero-Window, TLP, Keepalive,
    /// `TCP_USER_TIMEOUT`, `TCP_CORK`, `TIME_WAIT`) at `now_us`.
    pub fn poll_timers(
        &mut self,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> usize {
        self.observe_clock(now_us);
        let mut fired = 0usize;
        let candidates = core::mem::take(&mut self.timer_active);
        for slot in candidates {
            let idx = slot as usize;
            self.timer_tracked[idx] = false;
            let slot_gen = self.read_generation(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let h = ConnHandle::new(self.shard_id, slot, slot_gen);
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let state = hot.tcp_state();
            if state == TcpState::Closed {
                continue;
            }
            let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
            let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
            let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));

            // 1. TIME_WAIT 2MSL / orphaned FIN_WAIT2 expiry.
            let is_orphan_fin_wait2 =
                state == TcpState::FinWait2 && (hot.flags & HOT_FLAG_USER_CLOSED) != 0;
            if (state == TcpState::TimeWait || is_orphan_fin_wait2)
                && timers.timewait_deadline_us > 0
                && now_us >= timers.timewait_deadline_us
            {
                fired += 1;
                self.free_slot(h);
                continue;
            }

            // 2. TCP_USER_TIMEOUT check.
            if opts.user_timeout_ms > 0
                && timers.user_timeout_start_us > 0
                && now_us.saturating_sub(timers.user_timeout_start_us)
                    >= (opts.user_timeout_ms as u64) * 1_000
            {
                fired += 1;
                self.abort_connection_locked(
                    h,
                    &tuple,
                    &mut hot,
                    &mut meta,
                    &mut timers,
                    ETIMEDOUT.0,
                    actions,
                );
                continue;
            }

            // 3. Delayed ACK timer.
            if timers.delack_deadline_us > 0 && now_us >= timers.delack_deadline_us {
                fired += 1;
                timers.delack_deadline_us = 0;
                hot.flags &= !HOT_FLAG_NEED_ACK;
                opts.unacked_data_segs = 0;
                self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
            }

            // 4. TCP_CORK 200ms flush.
            if (opts.opt_flags & OPT_FLAG_CORK) != 0
                && self.aux[idx].cork_since_us > 0
                && now_us.saturating_sub(self.aux[idx].cork_since_us) >= DEFAULT_CORK_TIMEOUT_US
            {
                self.aux[idx].cork_since_us = 0;
                let saved = opts.opt_flags;
                opts.opt_flags &= !OPT_FLAG_CORK;
                self.emit_pending_for_conn(
                    idx,
                    &tuple,
                    &mut hot,
                    &mut warm,
                    &mut meta,
                    &mut timers,
                    &mut opts,
                    now_us,
                    sink,
                );
                opts.opt_flags = saved;
            }

            // 5a. RACK reorder timer (RFC 8985 §6.3): segments that were still inside the
            // reorder window on the last ACK.
            let reo_deadline = self.aux[idx].rack_reo_deadline_us;
            if reo_deadline > 0 && now_us >= reo_deadline {
                fired += 1;
                let aux = &mut self.aux[idx];
                let (lost, wait) =
                    aux.sent
                        .rack_detect_loss(&warm, &aux.scoreboard, hot.snd_una, now_us);
                aux.rack_reo_deadline_us = wait.unwrap_or(0);
                if let Some(range) = lost
                    && matches!(
                        state,
                        TcpState::Established
                            | TcpState::CloseWait
                            | TcpState::FinWait1
                            | TcpState::Closing
                            | TcpState::LastAck
                    )
                {
                    let eff_mss = self.effective_mss(&tuple, &warm, &opts);
                    if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                        self.enter_fast_recovery(idx, &tuple, &mut hot, &mut warm, eff_mss, now_us);
                    }
                    self.retransmit_range(
                        idx, &tuple, &mut hot, &mut warm, &mut meta, range, eff_mss, now_us, sink,
                    );
                }
            }

            if self.tlp_blocked(idx, &hot) {
                timers.tlp_deadline_us = 0;
            }

            // 5b. Tail Loss Probe (TLP, RFC 8985 §7.3).
            if self.config.enable_tlp
                && timers.tlp_deadline_us > 0
                && now_us >= timers.tlp_deadline_us
                && seq_lt(hot.snd_una, hot.snd_nxt)
                && matches!(
                    state,
                    TcpState::Established | TcpState::CloseWait | TcpState::FinWait1
                )
            {
                fired += 1;
                timers.tlp_deadline_us = 0;
                let eff_mss = self.effective_mss(&tuple, &warm, &opts);
                let in_flight = hot.snd_nxt.wrapping_sub(hot.snd_una) as usize;
                let unsent = self.tx_bufs[idx].len().saturating_sub(in_flight);
                if unsent > 0 && (in_flight as u32) < hot.snd_wnd {
                    // RFC 8985 §7.3: send 1 new segment if available and rwnd allows!
                    let send_len = unsent
                        .min(eff_mss as usize)
                        .min(hot.snd_wnd.saturating_sub(in_flight as u32) as usize);
                    if send_len > 0 {
                        let seq = hot.snd_nxt;
                        hot.snd_nxt = hot.snd_nxt.wrapping_add(send_len as u32);
                        self.emit_data_segment(
                            idx, &tuple, &mut hot, &mut warm, &mut meta, seq, in_flight, send_len,
                            eff_mss, false, now_us, false, sink,
                        );
                        warm.warm_flags |= WARM_FLAG_TLP_IN_FLIGHT;
                        self.aux[idx].sent.tlp_probe_seq = Some(seq);
                    }
                } else if let Some((ps, pe)) =
                    self.aux[idx]
                        .sent
                        .last_unacked_range(hot.snd_una, hot.snd_nxt, eff_mss)
                {
                    let len = pe.wrapping_sub(ps) as usize;
                    let off = ps.wrapping_sub(hot.snd_una) as usize;
                    if len > 0 && off + len <= self.tx_bufs[idx].len() {
                        self.emit_data_segment(
                            idx, &tuple, &mut hot, &mut warm, &mut meta, ps, off, len, eff_mss,
                            false, now_us, true, sink,
                        );
                        warm.warm_flags |= WARM_FLAG_TLP_IN_FLIGHT;
                        self.aux[idx].sent.tlp_probe_seq = Some(ps);
                        self.aux[idx].retransmits_total += 1;
                    }
                }
            }

            // 6. Zero-Window Persist timer.
            if timers.persist_deadline_us > 0 && now_us >= timers.persist_deadline_us {
                fired += 1;
                if hot.snd_wnd == 0 && !self.tx_bufs[idx].is_empty() {
                    // Emit zero-window probe (1 byte if snd_nxt == snd_una else 0-byte snd_una-1).
                    opts.persist_probes_sent = opts.persist_probes_sent.saturating_add(1);
                    let backoff = (hot.rto_us as u64)
                        .saturating_mul(1u64 << opts.persist_probes_sent.min(6))
                        .clamp(self.config.min_rto_us as u64, 60_000_000);
                    timers.persist_deadline_us = now_us.saturating_add(backoff);
                    self.emit_zero_window_probe(idx, &tuple, &hot, now_us, sink);
                } else {
                    timers.persist_deadline_us = 0;
                    warm.warm_flags &= !WARM_FLAG_PERSIST_ACTIVE;
                    opts.persist_probes_sent = 0;
                }
            }

            // 7. Retransmission Timeout (RTO, RFC 6298 + PLPMTUD black-hole check).
            if timers.rto_deadline_us > 0 && now_us >= timers.rto_deadline_us {
                fired += 1;
                warm.rto_count = warm.rto_count.saturating_add(1);
                self.aux[idx].retransmits_total += 1;

                let max_retries = if matches!(state, TcpState::SynSent | TcpState::SynReceived) {
                    opts.syn_retries.max(1)
                } else {
                    opts.max_retransmits.max(1)
                };

                if warm.rto_count > max_retries {
                    self.abort_connection_locked(
                        h,
                        &tuple,
                        &mut hot,
                        &mut meta,
                        &mut timers,
                        ETIMEDOUT.0,
                        actions,
                    );
                    continue;
                }

                // Exponential RTO backoff clamped to max_rto_us.
                hot.rto_us = hot
                    .rto_us
                    .saturating_mul(2)
                    .clamp(self.config.min_rto_us, self.config.max_rto_us);
                timers.rto_deadline_us = now_us.saturating_add(hot.rto_us as u64);
                timers.tlp_deadline_us = 0;
                warm.warm_flags &= !WARM_FLAG_TLP_IN_FLIGHT;
                self.aux[idx].rack_reo_deadline_us = 0;

                match state {
                    TcpState::SynSent => {
                        self.emit_syn(idx, &tuple, &hot, now_us, false, sink);
                    }
                    TcpState::SynReceived => {
                        self.emit_syn(idx, &tuple, &hot, now_us, true, sink);
                    }
                    TcpState::Established
                    | TcpState::CloseWait
                    | TcpState::FinWait1
                    | TcpState::Closing
                    | TcpState::LastAck => {
                        // RFC 4821 PLPMTUD black-hole check!
                        let eff_mss = self.effective_mss(&tuple, &warm, &opts);
                        if self.config.enable_plpmtud {
                            if warm.plpmtu_probe_size > 0 {
                                // Active PLPMTUD probe timed out -> lower search ceiling below failed probe!
                                self.aux[idx].plpmtu_ceiling_mss =
                                    warm.plpmtu_probe_size.saturating_sub(1);
                                warm.plpmtu_probe_size = 0;
                                self.aux[idx].plpmtu_probe_end_seq = None;
                            }
                            if rack::on_rto_blackhole_check(
                                &mut warm,
                                tuple.ip_version,
                                eff_mss as u16,
                            )
                            .is_some()
                            {
                                self.aux[idx].plpmtu_ceiling_mss =
                                    (eff_mss as u16).saturating_sub(1);
                            }
                        }
                        let new_eff_mss = self.effective_mss(&tuple, &warm, &opts);
                        self.aux[idx].scoreboard.reset();
                        self.aux[idx].high_rxt = hot.snd_una;
                        warm.snd_scoreboard = [(0, 0); 4];
                        warm.snd_scoreboard_count = 0;
                        hot.ca_state = CaState::Loss as u8;
                        hot.flags |= HOT_FLAG_IN_RECOVERY;
                        warm.recover_seq = hot.snd_nxt;
                        self.aux[idx].recovery_tsval = self.current_tsval(idx, &hot, now_us);
                        if !self.aux[idx].prior_cc.valid {
                            self.aux[idx].undo_retrans = 0;
                        }

                        self.aux[idx].hystart = None;
                        congestion::on_rto(
                            CongestionAlgo::from_u8(tuple.cc_algo),
                            &mut hot,
                            &mut warm,
                            new_eff_mss,
                            &mut self.aux[idx].prior_cc,
                        );
                        self.record_loss_event(idx, LossEventKind::Rto, &hot, now_us);

                        // Retransmit starting from snd_una (data or FIN).
                        let avail_tx = self.tx_bufs[idx].len();
                        if avail_tx > 0 {
                            let len = avail_tx.min(new_eff_mss as usize);
                            let include_fin = (hot.flags & HOT_FLAG_FIN_SENT) != 0
                                && len == avail_tx
                                && hot.snd_una.wrapping_add(len as u32 + 1) == hot.snd_nxt;
                            let rxt_seq = hot.snd_una;
                            self.emit_data_segment(
                                idx,
                                &tuple,
                                &mut hot,
                                &mut warm,
                                &mut meta,
                                rxt_seq,
                                0,
                                len,
                                new_eff_mss,
                                include_fin,
                                now_us,
                                true,
                                sink,
                            );
                            self.aux[idx].high_rxt = rxt_seq.wrapping_add(len as u32);
                            self.aux[idx].undo_retrans =
                                self.aux[idx].undo_retrans.saturating_add(1);
                        } else if (hot.flags & HOT_FLAG_FIN_SENT) != 0
                            && seq_lt(hot.snd_una, hot.snd_nxt)
                        {
                            self.emit_fin_only(idx, &tuple, &hot, hot.snd_una, now_us, sink);
                        }
                    }
                    _ => {
                        timers.rto_deadline_us = 0;
                    }
                }
            }

            // 8. TCP Keepalive timer (`SO_KEEPALIVE`).
            if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0
                && timers.keepalive_deadline_us > 0
                && now_us >= timers.keepalive_deadline_us
                && matches!(state, TcpState::Established | TcpState::CloseWait)
            {
                fired += 1;
                if opts.keepalive_probes_sent >= opts.keepcnt {
                    self.abort_connection_locked(
                        h,
                        &tuple,
                        &mut hot,
                        &mut meta,
                        &mut timers,
                        ETIMEDOUT.0,
                        actions,
                    );
                    continue;
                }
                opts.keepalive_probes_sent = opts.keepalive_probes_sent.saturating_add(1);
                if opts.user_timeout_ms > 0 && timers.user_timeout_start_us == 0 {
                    timers.user_timeout_start_us = now_us;
                }
                timers.keepalive_deadline_us =
                    now_us.saturating_add((opts.keepintvl_secs as u64).max(1) * 1_000_000);
                self.emit_keepalive_probe(idx, &tuple, &hot, now_us, sink);
            }

            // Clear deadlines that `poll_timers` never services in the current state/options so
            // `next_timer_deadline_us` and `poll_timers` agree and a past deadline can never spin.
            if state != TcpState::TimeWait
                && !(state == TcpState::FinWait2 && (hot.flags & HOT_FLAG_USER_CLOSED) != 0)
            {
                timers.timewait_deadline_us = 0;
            }
            if (opts.opt_flags & OPT_FLAG_CORK) == 0 {
                self.aux[idx].cork_since_us = 0;
            }
            if !self.config.enable_tlp
                || !seq_lt(hot.snd_una, hot.snd_nxt)
                || !matches!(
                    state,
                    TcpState::Established | TcpState::CloseWait | TcpState::FinWait1
                )
            {
                timers.tlp_deadline_us = 0;
            }
            if (opts.opt_flags & OPT_FLAG_KEEPALIVE) == 0
                || !matches!(state, TcpState::Established | TcpState::CloseWait)
            {
                timers.keepalive_deadline_us = 0;
            }

            hot.encode(self.hot.row_bytes_mut(idx));
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            timers.encode(self.timers.row_bytes_mut(idx));
            opts.encode(self.opts.row_bytes_mut(idx));

            if let Some(next_us) = self.slot_deadline_us_parts(state, &hot, &timers, &opts, idx) {
                self.arm_timer(idx, next_us);
            }
        }
        fired
    }

    pub(super) fn slot_deadline_us_parts(
        &self,
        state: TcpState,
        hot: &TcpHotRow,
        timers: &TimersRow,
        opts: &TcpOptsRow,
        idx: usize,
    ) -> Option<u64> {
        if state == TcpState::Closed {
            return None;
        }
        let timewait = if state == TcpState::TimeWait
            || (state == TcpState::FinWait2 && (hot.flags & HOT_FLAG_USER_CLOSED) != 0)
        {
            timers.timewait_deadline_us
        } else {
            0
        };
        let user_timeout = user_timeout_deadline_us(timers, opts);
        let cork = if (opts.opt_flags & OPT_FLAG_CORK) != 0 && self.aux[idx].cork_since_us > 0 {
            self.aux[idx]
                .cork_since_us
                .saturating_add(DEFAULT_CORK_TIMEOUT_US)
        } else {
            0
        };
        let tlp = if self.config.enable_tlp
            && seq_lt(hot.snd_una, hot.snd_nxt)
            && matches!(
                state,
                TcpState::Established | TcpState::CloseWait | TcpState::FinWait1
            ) {
            timers.tlp_deadline_us
        } else {
            0
        };
        let keepalive = if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0
            && matches!(state, TcpState::Established | TcpState::CloseWait)
        {
            timers.keepalive_deadline_us
        } else {
            0
        };
        [
            timewait,
            user_timeout,
            timers.delack_deadline_us,
            cork,
            self.aux[idx].rack_reo_deadline_us,
            tlp,
            timers.persist_deadline_us,
            timers.rto_deadline_us,
            keepalive,
        ]
        .into_iter()
        .filter(|&d| d > 0)
        .min()
    }

    pub(super) fn slot_deadline_us(&self, idx: usize) -> Option<u64> {
        let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let state = hot.tcp_state();
        if state == TcpState::Closed {
            return None;
        }
        let timers = TimersRow::decode(self.timers.row_bytes(idx));
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        self.slot_deadline_us_parts(state, &hot, &timers, &opts, idx)
    }

    /// Return the earliest armed timer deadline in this shard (for event-loop sleep scheduling).
    pub fn next_timer_deadline_us(&self) -> Option<u64> {
        let mut best: Option<u64> = None;
        for &slot in &self.timer_active {
            let idx = slot as usize;
            if (self.read_generation(idx) & 1) == 0 {
                continue;
            }
            if let Some(d) = self.slot_deadline_us(idx) {
                best = Some(match best {
                    Some(prev) => prev.min(d),
                    None => d,
                });
            }
        }
        best
    }

    // ========================================================================
    // ICMP Error Propagation (PMTUD / Unreachable)
    // ========================================================================

    #[allow(clippy::too_many_arguments)]
    pub fn on_icmp_packet_too_big(
        &mut self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        next_hop_mtu: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> bool {
        let key = FlowKey::new(local_ip, local_port, remote_ip, remote_port);
        let Some(h) = self.flow_map.get(&key) else {
            return false;
        };
        if !self.is_handle_live(h) {
            return false;
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let opt_overhead = if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            12
        } else {
            0
        };
        if let Some(new_mss) = rack::on_icmp_ptb(
            &mut warm,
            tuple.ip_version,
            next_hop_mtu,
            self.config.mtu,
            opt_overhead,
        ) {
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            // Immediately retransmit first unacked data at the smaller PMTU!
            if !self.tx_bufs[idx].is_empty() && seq_lt(hot.snd_una, hot.snd_nxt) {
                let len = self.tx_bufs[idx].len().min(new_mss as usize);
                let seq = hot.snd_una;
                self.emit_data_segment(
                    idx,
                    &tuple,
                    &mut hot,
                    &mut warm,
                    &mut meta,
                    seq,
                    0,
                    len,
                    new_mss as u32,
                    false,
                    now_us,
                    true,
                    sink,
                );
                hot.encode(self.hot.row_bytes_mut(idx));
                warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            }
            return true;
        }
        false
    }

    pub fn on_icmp_unreachable(
        &mut self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        errno: Errno,
        actions: &mut DeferredActions,
    ) -> bool {
        let key = FlowKey::new(local_ip, local_port, remote_ip, remote_port);
        let Some(h) = self.flow_map.get(&key) else {
            return false;
        };
        if !self.is_handle_live(h) {
            return false;
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        // RFC 1122: hard-fail non-synchronized SYN_SENT; store soft error on established connections.
        if hot.tcp_state() == TcpState::SynSent {
            self.abort_connection_locked(
                h,
                &tuple,
                &mut hot,
                &mut meta,
                &mut timers,
                errno.0,
                actions,
            );
        } else {
            meta.last_error = errno.0;
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            actions.push_wake(h.wait_token(), Readiness::ERR);
        }
        true
    }
}
