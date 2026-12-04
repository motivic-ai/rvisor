use super::*;

impl TcpShard {
    /// Lookup flow in this shard's O(1) `FlowMap` and process an incoming TCP segment.
    ///
    /// When `batch_mode` is `true` (bulk RX batch), clean in-order data ACKs may be
    /// coalesced until the end of the batch (`flush_pending_tx`).
    #[inline]
    pub fn on_segment(
        &mut self,
        seg: &ParsedTcpSegment<'_>,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
        batch_mode: bool,
    ) -> SegmentOutcome {
        self.observe_clock(now_us);
        let key = FlowKey::new(&seg.dst_ip, seg.dst_port, &seg.src_ip, seg.src_port);
        let Some(h) = self.flow_map.get(&key) else {
            return SegmentOutcome::NoMatchingFlow;
        };
        if !self.is_handle_live(h) {
            self.flow_map.remove(&key);
            return SegmentOutcome::NoMatchingFlow;
        }
        self.process_for_handle(h, seg, now_us, sink, actions, batch_mode)
    }

    pub(super) fn process_for_handle(
        &mut self,
        h: ConnHandle,
        seg: &ParsedTcpSegment<'_>,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
        batch_mode: bool,
    ) -> SegmentOutcome {
        let idx = h.index as usize;
        self.packets_processed += 1;
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let state = hot.tcp_state();

        if state == TcpState::Closed {
            return SegmentOutcome::NoMatchingFlow;
        }

        // Update stats.
        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_in += 1;
        stats.bytes_in += seg.payload.len() as u64;
        stats.encode(self.stats.row_bytes_mut(idx));

        // --------------------------------------------------------------------
        // State 1: SYN_SENT (Active Open & Simultaneous Open / Self-Connect)
        // --------------------------------------------------------------------
        if state == TcpState::SynSent {
            return self.on_segment_syn_sent(h, &mut tuple, &mut hot, seg, now_us, sink, actions);
        }

        // --------------------------------------------------------------------
        // State 2: TIME_WAIT (2MSL, RFC 1337 RST ignore, dup-FIN extend, SYN reuse)
        // --------------------------------------------------------------------
        if state == TcpState::TimeWait {
            return self.on_segment_time_wait(h, &tuple, &mut hot, seg, now_us, sink);
        }

        // --------------------------------------------------------------------
        // Synchronized & SYN_RECEIVED States
        // --------------------------------------------------------------------
        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let orig_warm = warm;
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let orig_meta = meta;
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let orig_timers = timers;
        let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let orig_opts = opts;

        // 1. Sequence acceptability check (RFC 9293 §3.10.7.4).
        let seg_len = seg.seg_len();
        let rcv_wnd = hot.rcv_wnd;
        let acceptable = if seg_len == 0 && rcv_wnd == 0 {
            seg.seq == hot.rcv_nxt
        } else if seg_len == 0 && rcv_wnd > 0 {
            seq_ge(seg.seq, hot.rcv_nxt) && seq_lt(seg.seq, hot.rcv_nxt.wrapping_add(rcv_wnd))
        } else if seg_len > 0 && rcv_wnd == 0 {
            false
        } else {
            let seg_end = seg.seq.wrapping_add(seg_len.saturating_sub(1));
            let wnd_end = hot.rcv_nxt.wrapping_add(rcv_wnd);
            (seq_ge(seg.seq, hot.rcv_nxt) && seq_lt(seg.seq, wnd_end))
                || (seq_ge(seg_end, hot.rcv_nxt) && seq_lt(seg_end, wnd_end))
        };

        // 2. RFC 5961 §3.2 RST validation BEFORE PAWS!
        if (seg.flags & TCP_RST) != 0 {
            if !acceptable {
                // Out-of-window RST: silently drop!
                self.segments_invalid_in += 1;
                return SegmentOutcome::Handled;
            }
            if seg.seq == hot.rcv_nxt {
                // Exact match RST -> abort connection immediately!
                self.segments_valid_in += 1;
                self.abort_connection_locked(
                    h,
                    &tuple,
                    &mut hot,
                    &mut meta,
                    &mut timers,
                    Errno::ECONNRESET.0,
                    actions,
                );
                return SegmentOutcome::Handled;
            }
            // In-window but non-exact RST -> RFC 5961 Challenge ACK!
            self.segments_valid_in += 1;
            self.maybe_send_challenge_ack(idx, &tuple, &hot, now_us, sink);
            return SegmentOutcome::Handled;
        }

        // 3. RFC 7323 §5 PAWS check (for non-RST segments when Timestamps negotiated).
        let ts_recent_fresh =
            now_us.saturating_sub(self.aux[idx].last_ts_update_us) < PAWS_IDLE_EXEMPT_US;
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0
            && state.is_synchronized()
            && let Some((tsval, _)) = seg.options.timestamp
            && hot.ts_recent != 0
            && ts_recent_fresh
            && seq_lt(tsval.wrapping_add(PAWS_WINDOW), hot.ts_recent)
            && !Self::paws_disordered_ack(&tuple, &hot, seg, tsval)
        {
            self.paws_drops += 1;
            self.segments_invalid_in += 1;
            self.maybe_send_challenge_ack(idx, &tuple, &hot, now_us, sink);
            return SegmentOutcome::Handled;
        }

        if !acceptable {
            self.segments_invalid_in += 1;
            if state == TcpState::SynReceived {
                // RFC 9293 + RFC 5961 §7: unacceptable non-RST in SYN_RECEIVED -> rate-limited ACK.
                if self.consume_challenge_ack_budget(now_us) {
                    self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                }
            } else {
                // Out-of-window segment (e.g. keepalive probe or old duplicate): rate-limited ACK.
                if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 && !seg.payload.is_empty() {
                    let end = seg.seq.wrapping_add(seg.payload.len() as u32);
                    if seq_le(end, hot.rcv_nxt) {
                        self.aux[idx].ooo.record_dsack(seg.seq, end);
                    }
                }
                if self.consume_challenge_ack_budget(now_us) {
                    self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                }
            }
            hot.encode(self.hot.row_bytes_mut(idx));
            if meta != orig_meta {
                meta.encode(self.buf_meta.row_bytes_mut(idx));
            }
            if timers != orig_timers {
                timers.encode(self.timers.row_bytes_mut(idx));
            }
            return SegmentOutcome::Handled;
        }

        self.segments_valid_in += 1;

        // 4. RFC 5961 §4.2 SYN in synchronized state -> Challenge ACK!
        if (seg.flags & TCP_SYN) != 0 && state.is_synchronized() {
            self.maybe_send_challenge_ack(idx, &tuple, &hot, now_us, sink);
            return SegmentOutcome::Handled;
        }

        // Non-ACK segment in synchronized / SYN_RECEIVED states is dropped.
        if (seg.flags & TCP_ACK) == 0 {
            return SegmentOutcome::Handled;
        }

        // Update timestamp recent per RFC 7323 §4.3; an outdated one (§5.5) is replaced.
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0
            && let Some((tsval, _)) = seg.options.timestamp
            && seq_le(seg.seq, hot.last_ack_sent)
            && (seq_ge(tsval, hot.ts_recent) || !ts_recent_fresh)
        {
            hot.ts_recent = tsval;
            self.aux[idx].last_ts_update_us = now_us;
        }

        // ECN: CE mark in IP header sets ECN-Echo on outgoing ACKs.
        if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 && (seg.dscp_ecn & 0x03) == 0x03 {
            warm.warm_flags |= WARM_FLAG_ECN_ECHO;
            if let Some(v2) = &mut self.ecn_v2 {
                let mut ecn_row = EcnTelemetryV2Row::decode(v2.row_bytes(idx));
                ecn_row.ecn_ce_marks = ecn_row.ecn_ce_marks.saturating_add(1);
                ecn_row.encode(v2.row_bytes_mut(idx));
            }
        }
        if (seg.flags & TCP_CWR) != 0 {
            warm.warm_flags &= !WARM_FLAG_ECN_ECHO;
        }

        let mut outcome = SegmentOutcome::Handled;
        let mut wake_mask = Readiness::EMPTY;

        // --------------------------------------------------------------------
        // 5. Handle ACK field
        // --------------------------------------------------------------------
        if state == TcpState::SynReceived {
            if seq_gt(seg.ack, hot.snd_una) && seq_le(seg.ack, hot.snd_nxt) {
                // 3-way handshake complete!
                hot.snd_una = seg.ack;
                hot.state = TcpState::Established as u8;
                let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                    tuple.snd_wscale
                } else {
                    0
                };
                hot.snd_wnd = (seg.window as u32) << shift;
                hot.snd_wl1 = seg.seq;
                hot.snd_wl2 = seg.ack;
                meta.max_snd_wnd = meta.max_snd_wnd.max(hot.snd_wnd);
                timers.rto_deadline_us = 0;
                warm.rto_count = 0;
                // Measure handshake RTT!
                if timers.last_activity_us > 0 && now_us > timers.last_activity_us {
                    let rtt_us = (now_us - timers.last_activity_us).min(u32::MAX as u64) as u32;
                    self.update_rtt(idx, &mut hot, &mut warm, rtt_us);
                }
                if (tuple.flags & TUPLE_FLAG_PASSIVE_OPEN) != 0 && tuple.listener_id != 0 {
                    if !self.aux[idx].deferred_accept_waiting || !seg.payload.is_empty() {
                        self.aux[idx].deferred_accept_waiting = false;
                        outcome = SegmentOutcome::PassiveEstablished {
                            listener_id: tuple.listener_id,
                            child: h,
                        };
                    }
                } else {
                    wake_mask |= Readiness::OUT;
                }
            } else {
                // Invalid ACK in SYN_RECEIVED -> send RST with seq = seg.ack!
                self.emit_stateless_rst(
                    &seg.dst_ip,
                    &seg.src_ip,
                    seg.dst_port,
                    seg.src_port,
                    seg.ack,
                    0,
                    false,
                    sink,
                );
                return SegmentOutcome::Handled;
            }
        } else {
            // RFC 5961 §5.2 ACK validity check.
            let max_wnd = meta.max_snd_wnd.max(hot.snd_wnd).max(65_535);
            let ack_too_high = seq_gt(seg.ack, hot.snd_nxt);
            let ack_too_old = seq_lt(seg.ack, hot.snd_una.wrapping_sub(max_wnd));
            if ack_too_high || ack_too_old {
                self.maybe_send_challenge_ack(idx, &tuple, &hot, now_us, sink);
                return SegmentOutcome::Handled;
            }

            let eff_mss = self.effective_mss(&tuple, &warm, &opts);
            let prev_una = hot.snd_una;
            let acked_new = seq_gt(seg.ack, hot.snd_una);

            // Detect D-SACK (RFC 2883) before mutating scoreboard.
            let dsack_block = if seg.options.sack_count > 0 {
                SackScoreboard::detect_dsack(
                    seg.ack,
                    &seg.options.sack_blocks,
                    seg.options.sack_count as usize,
                )
            } else {
                None
            };
            let dsack_seen = dsack_block.is_some();
            if dsack_seen && let Some(v2) = &mut self.ecn_v2 {
                let mut ecn_row = EcnTelemetryV2Row::decode(v2.row_bytes(idx));
                ecn_row.dsack_dups = ecn_row.dsack_dups.saturating_add(1);
                ecn_row.encode(v2.row_bytes_mut(idx));
            }

            // Update RFC 6675 sender SACK scoreboard from incoming SACK blocks.
            let sacked_before = self.aux[idx].scoreboard.sacked_bytes();
            let mut new_sack_info = false;
            if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 && seg.options.sack_count > 0 {
                let start_idx = usize::from(dsack_seen);
                for &(l, r) in seg
                    .options
                    .sack_blocks
                    .iter()
                    .take(seg.options.sack_count as usize)
                    .skip(start_idx)
                {
                    if seq_gt(r, seg.ack) && seq_le(r, hot.snd_nxt) && seq_lt(l, r) {
                        let cl = if seq_lt(l, seg.ack) { seg.ack } else { l };
                        if self.aux[idx].scoreboard.insert_range(cl, r) {
                            new_sack_info = true;
                        }
                    }
                }
            }

            // RFC 7323 TSecr RTT measurement & Eifel spurious recovery detection.
            let mut rtt_measured_us: Option<u32> = None;
            if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0
                && let Some((_, tsecr)) = seg.options.timestamp
                && tsecr != 0
                && (acked_new || new_sack_info)
            {
                let ts_now = self.current_tsval(idx, &hot, now_us);
                let diff_ms = ts_now.wrapping_sub(tsecr);
                if diff_ms < 600_000 {
                    rtt_measured_us = Some(diff_ms.saturating_mul(1_000).max(1_000));
                }
                // Eifel spurious retransmission check (RFC 3522): TSecr predates recovery entry!
                if self.aux[idx].prior_cc.valid
                    && self.aux[idx].recovery_tsval != 0
                    && seq_lt(tsecr, self.aux[idx].recovery_tsval)
                    && acked_new
                {
                    congestion::undo_spurious_loss(
                        &mut hot,
                        &mut warm,
                        &mut self.aux[idx].prior_cc,
                    );
                    hot.flags &= !HOT_FLAG_IN_RECOVERY;
                    hot.ca_state = CaState::Open as u8;
                    // The "lost" segments were only late: reordering, as Linux learns it here.
                    warm.warm_flags |= WARM_FLAG_REORDERED;
                    self.record_loss_event(idx, LossEventKind::Undo, &hot, now_us);
                }
            }

            // D-SACK undo, like Linux once every retransmission of the episode came back as a
            // duplicate (`undo_retrans`).
            if dsack_seen && self.aux[idx].prior_cc.valid && self.aux[idx].undo_retrans > 0 {
                let aux = &mut self.aux[idx];
                aux.undo_retrans -= 1;
                if aux.undo_retrans == 0 {
                    congestion::undo_spurious_loss(&mut hot, &mut warm, &mut aux.prior_cc);
                    self.record_loss_event(idx, LossEventKind::Undo, &hot, now_us);
                }
            }

            // RFC 8985 RACK update.
            let rack_rtt = if self.config.enable_rack && (acked_new || new_sack_info) {
                let sack_slice = &seg.options.sack_blocks[..seg.options.sack_count as usize];
                self.aux[idx].sent.rack_update(
                    &mut warm, &hot, prev_una, seg.ack, sack_slice, dsack_seen, now_us,
                )
            } else {
                None
            };

            // RFC 8985 §6.2 step 5 on every ACK for outstanding data; segments still inside the
            // reorder window arm the reorder timer.
            let una = if acked_new { seg.ack } else { hot.snd_una };
            let rack_lost = if self.config.enable_rack
                && seq_lt(una, hot.snd_nxt)
                && (acked_new || new_sack_info || seg.ack == hot.snd_una)
            {
                let aux = &mut self.aux[idx];
                let (lost, wait) = aux
                    .sent
                    .rack_detect_loss(&warm, &aux.scoreboard, una, now_us);
                aux.rack_reo_deadline_us = wait.unwrap_or(0);
                if let Some(w) = wait {
                    self.arm_timer(idx, w);
                }
                lost
            } else {
                None
            };

            if let Some(rtt) = rtt_measured_us.or(rack_rtt) {
                self.update_rtt(idx, &mut hot, &mut warm, rtt);
            }

            // Reset keepalive / user timeout activity.
            timers.last_activity_us = now_us;
            opts.keepalive_probes_sent = 0;
            if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0
                && matches!(hot.tcp_state(), TcpState::Established | TcpState::CloseWait)
            {
                timers.keepalive_deadline_us =
                    now_us.saturating_add((opts.keepidle_secs as u64) * 1_000_000);
                self.arm_timer(idx, timers.keepalive_deadline_us);
            }

            // Window update (RFC 9293 §3.10.7.4).
            let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                tuple.snd_wscale
            } else {
                0
            };
            let new_snd_wnd = (seg.window as u32) << shift;
            let prev_snd_wnd = hot.snd_wnd;
            if seq_lt(hot.snd_wl1, seg.seq)
                || (hot.snd_wl1 == seg.seq
                    && (seq_lt(hot.snd_wl2, seg.ack)
                        || (hot.snd_wl2 == seg.ack && new_snd_wnd > hot.snd_wnd)))
            {
                hot.snd_wnd = new_snd_wnd;
                hot.snd_wl1 = seg.seq;
                hot.snd_wl2 = seg.ack;
                meta.max_snd_wnd = meta.max_snd_wnd.max(new_snd_wnd);
            }

            if hot.snd_wnd > 0 && (warm.warm_flags & WARM_FLAG_PERSIST_ACTIVE) != 0 {
                warm.warm_flags &= !WARM_FLAG_PERSIST_ACTIVE;
                timers.persist_deadline_us = 0;
                opts.persist_probes_sent = 0;
                wake_mask |= Readiness::OUT;
            }

            // ECN-Echo handling on sender: trigger CWR & halve cwnd once per RTT.
            if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 && (seg.flags & TCP_ECE) != 0 {
                if let Some(v2) = &mut self.ecn_v2 {
                    let mut ecn_row = EcnTelemetryV2Row::decode(v2.row_bytes(idx));
                    ecn_row.ece_acks_rx = ecn_row.ece_acks_rx.saturating_add(1);
                    ecn_row.encode(v2.row_bytes_mut(idx));
                }
                if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                    self.aux[idx].hystart = None;
                    congestion::on_loss(
                        CongestionAlgo::from_u8(tuple.cc_algo),
                        &mut hot,
                        &mut warm,
                        eff_mss,
                        now_us,
                        &mut self.aux[idx].prior_cc,
                    );
                    warm.recover_seq = hot.snd_nxt;
                    warm.warm_flags |= WARM_FLAG_ECN_CWR_NEEDED;
                    hot.ca_state = CaState::Cwr as u8;
                }
            }

            let mut need_fast_retransmit: Option<(u32, u32)> = None;

            if acked_new {
                self.aux[idx].last_ack_recv_us = now_us;
                let acked_total = seg.ack.wrapping_sub(hot.snd_una);
                hot.snd_una = seg.ack;
                self.aux[idx].scoreboard.delete_up_to(seg.ack);
                warm.rto_count = 0;
                warm.warm_flags &= !WARM_FLAG_TLP_IN_FLIGHT;
                self.aux[idx].sent.tlp_probe_seq = None;

                // Confirm PLPMTUD probe ONLY if the full probe segment was actually acknowledged!
                if self.config.enable_plpmtud
                    && warm.plpmtu_probe_size > 0
                    && let Some(probe_end) = self.aux[idx].plpmtu_probe_end_seq
                    && seq_ge(hot.snd_una, probe_end)
                {
                    self.aux[idx].plpmtu_probe_end_seq = None;
                    let ceil = if self.aux[idx].plpmtu_ceiling_mss > 0 {
                        self.aux[idx].plpmtu_ceiling_mss
                    } else {
                        tuple.local_mss.min(tuple.remote_mss)
                    };
                    let _ = rack::on_plpmtu_probe_acked(&mut warm, tuple.ip_version, ceil);
                }

                // Consume acknowledged payload bytes from tx_buf (excluding FIN seq if present).
                let tx_before = self.tx_bufs[idx].len();
                let fin_acked = (hot.flags & HOT_FLAG_FIN_SENT) != 0
                    && hot.snd_una == hot.snd_nxt
                    && (acked_total as usize) > tx_before;
                let data_acked = if fin_acked {
                    tx_before
                } else {
                    (acked_total as usize).min(tx_before)
                };
                if data_acked > 0 {
                    // Track bytes delivered per propagation RTT (`rack_min_rtt_us`) so send-buffer
                    // autotuning scales with real BDP without a queuing-delay feedback loop and
                    // without inflating on sub-millisecond local links whose receive window was
                    // opened by the 10 ms rcv-autotuning floor.
                    let min_rtt_us = if warm.rack_min_rtt_us > 0 {
                        u64::from(warm.rack_min_rtt_us)
                    } else {
                        u64::from(hot.srtt_us)
                    };
                    if min_rtt_us > 0 {
                        // Average delivery rate over at least 1 ms (or 1 RTT on WAN) so a single
                        // batched ACK delivery on a sub-millisecond local link cannot spike BDP.
                        let window_us = min_rtt_us.max(1_000);
                        let aux = &mut self.aux[idx];
                        if aux.bdp_window_start_us == 0 {
                            aux.bdp_window_start_us = now_us;
                            aux.bdp_window_bytes = data_acked as u32;
                        } else {
                            aux.bdp_window_bytes =
                                aux.bdp_window_bytes.saturating_add(data_acked as u32);
                            let elapsed = now_us.saturating_sub(aux.bdp_window_start_us);
                            if elapsed >= window_us {
                                let bdp = (u128::from(aux.bdp_window_bytes)
                                    * u128::from(min_rtt_us)
                                    / u128::from(elapsed))
                                .min(u128::from(u32::MAX))
                                    as u32;
                                aux.est_bdp = aux.est_bdp.max(bdp);
                                aux.bdp_window_bytes = 0;
                                aux.bdp_window_start_us = now_us;
                            }
                        }
                    }

                    // Linux tcp_sndbuf_expand: a writer the send buffer held back gets room for
                    // two effective BDPs (bounded by cwnd, max_snd_wnd, and measured BDP), up
                    // to `max_sndbuf`, unless it set SO_SNDBUF.
                    if self.tx_bufs[idx].available() < eff_mss as usize
                        && (opts.opt_flags & OPT_FLAG_SNDBUF_LOCK) == 0
                    {
                        let target = hot
                            .cwnd
                            .min(meta.max_snd_wnd)
                            .min(self.aux[idx].est_bdp)
                            .saturating_mul(2)
                            .min(self.config.max_sndbuf);
                        if target > meta.tx_cap {
                            meta.tx_cap = target;
                            self.tx_bufs[idx].set_capacity(target as usize);
                        }
                    }
                    self.tx_bufs[idx].consume(data_acked, &mut self.extent_pool);
                    meta.tx_len = self.tx_bufs[idx].len() as u32;
                    wake_mask |= Readiness::OUT;
                }

                // Check FIN ACK state transitions.
                if fin_acked {
                    match hot.tcp_state() {
                        TcpState::FinWait1 => {
                            hot.state = TcpState::FinWait2 as u8;
                            timers.rto_deadline_us = 0;
                            if (hot.flags & HOT_FLAG_USER_CLOSED) != 0 {
                                timers.timewait_deadline_us =
                                    now_us.saturating_add(self.config.timewait_us);
                                self.arm_timer(idx, timers.timewait_deadline_us);
                            }
                        }
                        TcpState::Closing => {
                            hot.state = TcpState::TimeWait as u8;
                            timers.rto_deadline_us = 0;
                            timers.timewait_deadline_us =
                                now_us.saturating_add(self.config.timewait_us);
                            self.arm_timer(idx, timers.timewait_deadline_us);
                        }
                        TcpState::LastAck => {
                            hot.state = TcpState::Closed as u8;
                            timers = TimersRow::default();
                            self.remove_from_flow_map(&tuple, h);
                        }
                        _ => {}
                    }
                }

                // Recovery exit or partial ACK handling!
                if (hot.flags & HOT_FLAG_IN_RECOVERY) != 0 {
                    if seq_ge(hot.snd_una, warm.recover_seq) {
                        // Full recovery complete!
                        hot.flags &= !HOT_FLAG_IN_RECOVERY;
                        hot.dup_acks = 0;
                        if hot.ca_state == CaState::Recovery as u8 {
                            hot.cwnd = hot.ssthresh;
                        }
                        hot.ca_state = CaState::Open as u8;
                        self.aux[idx].high_rxt = hot.snd_una;
                        self.record_loss_event(idx, LossEventKind::Exit, &hot, now_us);
                    } else {
                        // Partial ACK during recovery: the next lost hole above HighRxt (RFC 6675
                        // NextSeg rule 1), else what RACK found lost. Then, after an RTO, the next
                        // unSACKed segment above HighRxt (go-back-N); in fast recovery, snd_una
                        // once, so a lost tail does not wait for the RTO.
                        if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
                            let sb = &self.aux[idx].scoreboard;
                            let high_rxt = self.aux[idx].high_rxt;
                            let from = high_rxt.max_seq(hot.snd_una);
                            let loss = hot.ca_state == CaState::Loss as u8;
                            need_fast_retransmit = sb
                                .next_lost_hole(from, hot.snd_nxt, eff_mss)
                                .or(rack_lost)
                                .or_else(|| {
                                    if loss {
                                        sb.first_unsacked(from, hot.snd_nxt, eff_mss)
                                    } else if seq_ge(hot.snd_una, high_rxt) {
                                        sb.first_unsacked(hot.snd_una, hot.snd_nxt, eff_mss)
                                    } else {
                                        None
                                    }
                                });
                        } else {
                            let end = hot.snd_una.wrapping_add(eff_mss).min_seq(hot.snd_nxt);
                            if seq_lt(hot.snd_una, end) {
                                need_fast_retransmit = Some((hot.snd_una, end));
                            }
                        }
                    }
                } else {
                    hot.dup_acks = 0;
                    hot.ca_state = CaState::Open as u8;
                    if data_acked > 0 && hot.cwnd < meta.max_snd_wnd {
                        let mut in_css = false;
                        if self.config.hystart_min_rtt_thresh_us > 0 && hot.cwnd < hot.ssthresh {
                            let hs = self.aux[idx]
                                .hystart
                                .get_or_insert_with(|| Box::new(HyStartState::default()));
                            let probe_rtt = hs.sample_probe_rtt(hot.snd_una, now_us);
                            let hystart_rtt = rack_rtt.or(probe_rtt);
                            hs.on_ack_rtt(
                                &mut hot,
                                hystart_rtt,
                                self.config.hystart_min_rtt_thresh_us,
                            );
                            in_css = hs.in_css;
                            if hot.cwnd >= hot.ssthresh {
                                self.aux[idx].hystart = None;
                            }
                        } else if self.aux[idx].hystart.is_some() {
                            self.aux[idx].hystart = None;
                        }
                        congestion::on_ack(
                            CongestionAlgo::from_u8(tuple.cc_algo),
                            &mut hot,
                            &mut warm,
                            data_acked as u32,
                            eff_mss,
                            now_us,
                            in_css,
                        );
                    } else if data_acked > 0 && self.aux[idx].hystart.is_some() {
                        // Drop any queued HyStart++ probes while rwnd-limited so a later
                        // window expansion cannot feed a pause duration as a synthetic RTT
                        // or retain `Box<HyStartState>` across wraparound.
                        self.aux[idx].hystart = None;
                    }
                }

                // Update RTO & TLP timers.
                if hot.snd_una == hot.snd_nxt {
                    timers.rto_deadline_us = 0;
                    timers.tlp_deadline_us = 0;
                    timers.user_timeout_start_us = 0;
                    self.aux[idx].rack_reo_deadline_us = 0;
                } else {
                    timers.rto_deadline_us = now_us.saturating_add(hot.rto_us as u64);
                    if self.config.enable_tlp && !self.tlp_blocked(idx, &hot) {
                        let flight = hot.snd_nxt.wrapping_sub(hot.snd_una);
                        timers.tlp_deadline_us = SentSegTracker::compute_tlp_deadline(
                            &hot,
                            &warm,
                            flight,
                            eff_mss,
                            timers.rto_deadline_us,
                            now_us,
                        );
                    }
                    let tlp = Some(timers.tlp_deadline_us).filter(|&d| d > 0);
                    self.arm_timer(idx, tlp.unwrap_or(u64::MAX).min(timers.rto_deadline_us));
                }
            } else if seg.ack == hot.snd_una
                && seq_lt(hot.snd_una, hot.snd_nxt)
                && seg.payload.is_empty()
                && (seg.flags & TCP_FIN) == 0
                && new_snd_wnd == prev_snd_wnd
            {
                // Duplicate ACK!
                hot.dup_acks = hot.dup_acks.saturating_add(1);
                if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                    hot.ca_state = CaState::Disorder as u8;
                }

                // Check SACK loss / RACK loss / classic 3 dupACK trigger!
                let sack_lost = if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
                    let from = if (hot.flags & HOT_FLAG_IN_RECOVERY) != 0 {
                        self.aux[idx].high_rxt.max_seq(hot.snd_una)
                    } else {
                        hot.snd_una
                    };
                    self.aux[idx]
                        .scoreboard
                        .next_lost_hole(from, hot.snd_nxt, eff_mss)
                } else {
                    None
                };

                let trigger_loss = sack_lost.is_some() || rack_lost.is_some() || hot.dup_acks >= 3;
                if trigger_loss {
                    if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                        self.enter_fast_recovery(idx, &tuple, &mut hot, &mut warm, eff_mss, now_us);
                    }
                    let una_retransmitted = seq_gt(self.aux[idx].high_rxt, hot.snd_una);
                    need_fast_retransmit = sack_lost.or(rack_lost).or_else(|| {
                        if hot.dup_acks == 3 && !una_retransmitted {
                            let end = hot.snd_una.wrapping_add(eff_mss).min_seq(hot.snd_nxt);
                            if seq_lt(hot.snd_una, end) {
                                Some((hot.snd_una, end))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    });
                }
            }

            // RACK loss on an ACK neither path above handles (it advances in Open, or changes
            // the window or carries data, so it is not a duplicate ACK).
            if need_fast_retransmit.is_none()
                && let Some(lost) = rack_lost
            {
                if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                    self.enter_fast_recovery(idx, &tuple, &mut hot, &mut warm, eff_mss, now_us);
                }
                need_fast_retransmit = Some(lost);
            }

            // Perform SACK/RACK/NewReno fast retransmit immediately!
            if let Some(range) = need_fast_retransmit {
                self.retransmit_range(
                    idx, &tuple, &mut hot, &mut warm, &mut meta, range, eff_mss, now_us, sink,
                );
            }
            if hot.ca_state == CaState::Loss as u8 && acked_new {
                // RFC 5681 slow start after the RTO, go-back-N as fast as the window opens.
                let acked = seg.ack.wrapping_sub(prev_una);
                congestion::on_ack(
                    CongestionAlgo::from_u8(tuple.cc_algo),
                    &mut hot,
                    &mut warm,
                    acked,
                    eff_mss,
                    now_us,
                    false,
                );
                self.retransmit_go_back_n(
                    idx, &tuple, &mut hot, &mut warm, &mut meta, eff_mss, now_us, sink,
                );
            }
            if hot.ca_state == CaState::Recovery as u8 {
                let acked = if acked_new {
                    seg.ack.wrapping_sub(prev_una)
                } else {
                    0
                };
                self.reduce_cwnd(idx, &mut hot, acked, sacked_before, eff_mss);
            }
            if self.tlp_blocked(idx, &hot) {
                timers.tlp_deadline_us = 0;
            }
        }

        // Sync top-4 SACK scoreboard back to warm column if SACK active.
        if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
            let (sb4, sb_cnt) = self.aux[idx].scoreboard.export_top4();
            warm.snd_scoreboard = sb4;
            warm.snd_scoreboard_count = sb_cnt;
        }

        // --------------------------------------------------------------------
        // 6. Process Incoming Payload & FIN
        // --------------------------------------------------------------------
        let mut send_immediate_ack = false;
        let has_data = !seg.payload.is_empty();
        let has_fin = (seg.flags & TCP_FIN) != 0;

        if has_data || has_fin {
            // If user already closed the socket (`close()`), receiving new payload triggers RST!
            if has_data && (hot.flags & HOT_FLAG_USER_CLOSED) != 0 {
                self.emit_stateless_rst(
                    &tuple.local_addr(),
                    &tuple.remote_addr(),
                    tuple.local_port,
                    tuple.remote_port,
                    hot.snd_nxt,
                    0,
                    false,
                    sink,
                );
                self.abort_connection_locked(
                    h,
                    &tuple,
                    &mut hot,
                    &mut meta,
                    &mut timers,
                    Errno::ECONNRESET.0,
                    actions,
                );
                return SegmentOutcome::Handled;
            }

            if has_data {
                self.aux[idx].last_data_recv_us = now_us;
            }

            // Trim segment to receive window `[rcv_nxt, rcv_nxt + rcv_wnd)`.
            let mut seg_seq = seg.seq;
            let mut seg_data = seg.payload;
            let mut seg_fin = has_fin;

            if seq_lt(seg_seq, hot.rcv_nxt) {
                let overlap = hot.rcv_nxt.wrapping_sub(seg_seq) as usize;
                if overlap >= seg_data.len() {
                    // Entire payload is duplicate -> record RFC 2883 D-SACK!
                    if !seg_data.is_empty() && (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
                        self.aux[idx]
                            .ooo
                            .record_dsack(seg_seq, seg_seq.wrapping_add(seg_data.len() as u32));
                    }
                    seg_data = &[];
                    seg_seq = hot.rcv_nxt;
                    if overlap > seg.payload.len() {
                        seg_fin = false;
                    }
                    send_immediate_ack = true;
                } else {
                    if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
                        self.aux[idx].ooo.record_dsack(seg_seq, hot.rcv_nxt);
                    }
                    seg_data = &seg_data[overlap..];
                    seg_seq = hot.rcv_nxt;
                }
            }

            // Clamp right edge to advertised receive window.
            let wnd_end = hot.rcv_nxt.wrapping_add(hot.rcv_wnd);
            if seq_ge(seg_seq, wnd_end) {
                seg_data = &[];
                if seg_seq != wnd_end {
                    seg_fin = false;
                }
                send_immediate_ack = true;
            } else {
                let max_accept = wnd_end.wrapping_sub(seg_seq) as usize;
                if seg_data.len() > max_accept {
                    seg_data = &seg_data[..max_accept];
                    seg_fin = false;
                }
            }

            if seg_seq == hot.rcv_nxt {
                // In-order delivery!
                let mut delivered_bytes = 0usize;
                let mut fin_delivered = false;

                if !seg_data.is_empty() {
                    if (hot.flags & HOT_FLAG_SHUT_RD) == 0 {
                        let written =
                            self.rx_bufs[idx].write_unchecked_cap(seg_data, &mut self.extent_pool);
                        self.mark_buf_active(idx);
                        delivered_bytes += written;
                    } else {
                        delivered_bytes += seg_data.len();
                    }
                    hot.rcv_nxt = hot.rcv_nxt.wrapping_add(seg_data.len() as u32);
                }

                if seg_fin {
                    hot.rcv_nxt = hot.rcv_nxt.wrapping_add(1);
                    fin_delivered = true;
                }

                // RFC 5681 §4.2: a segment that fills a gap is acknowledged at once.
                let filled_gap = !self.aux[idx].ooo.is_empty();
                if filled_gap {
                    send_immediate_ack = true;
                }
                // Drain any newly contiguous out-of-order segments!
                if !fin_delivered && filled_gap {
                    let ready = self.aux[idx].ooo.pop_contiguous(hot.rcv_nxt);
                    for ooo_seg in ready {
                        let ooo_end = ooo_seg.seq.wrapping_add(ooo_seg.data.len() as u32);
                        if seq_gt(ooo_end, hot.rcv_nxt) {
                            let skip = hot.rcv_nxt.wrapping_sub(ooo_seg.seq) as usize;
                            let slice = &ooo_seg.data[skip..];
                            if !slice.is_empty() {
                                if (hot.flags & HOT_FLAG_SHUT_RD) == 0 {
                                    self.rx_bufs[idx]
                                        .write_unchecked_cap(slice, &mut self.extent_pool);
                                    self.mark_buf_active(idx);
                                }
                                delivered_bytes += slice.len();
                                hot.rcv_nxt = hot.rcv_nxt.wrapping_add(slice.len() as u32);
                            }
                        }
                        if ooo_seg.has_fin {
                            hot.rcv_nxt = hot.rcv_nxt.wrapping_add(1);
                            fin_delivered = true;
                            break;
                        }
                    }
                }

                if delivered_bytes > 0 {
                    meta.rx_len = self.rx_bufs[idx].len() as u32;
                    wake_mask |= Readiness::IN;
                    if self.aux[idx].deferred_accept_waiting && tuple.listener_id != 0 {
                        self.aux[idx].deferred_accept_waiting = false;
                        outcome = SegmentOutcome::PassiveEstablished {
                            listener_id: tuple.listener_id,
                            child: h,
                        };
                    }
                    // Update receive window without ever shrinking advertised right edge!
                    self.recompute_rcv_wnd(idx, &mut hot, &mut meta);

                    // Delayed ACK vs immediate ACK logic:
                    // A GSO/GRO super-packet (or coalesced OOO delivery) carries multiple
                    // wire segments; count receive-MSS-sized segments so it ACKs immediately
                    // rather than stalling for the 40ms delayed-ACK timer.
                    let rcv_mss = {
                        let base = if tuple.local_mss > 0 {
                            tuple.local_mss as u32
                        } else {
                            self.calc_local_mss(tuple.ip_version, opts.maxseg_override) as u32
                        };
                        let opt_overhead: u32 = if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                            12
                        } else {
                            0
                        };
                        base.saturating_sub(opt_overhead).max(64) as usize
                    };
                    let segs_delivered =
                        delivered_bytes.div_ceil(rcv_mss).min(u8::MAX as usize) as u8;
                    opts.unacked_data_segs = opts.unacked_data_segs.saturating_add(segs_delivered);
                    let quickack = (opts.opt_flags & OPT_FLAG_QUICKACK) != 0;
                    if !self.config.enable_delayed_ack
                        || quickack
                        || opts.unacked_data_segs >= 2
                        || tuple.remote_addr().is_loopback()
                    {
                        send_immediate_ack = true;
                    } else {
                        hot.flags |= HOT_FLAG_NEED_ACK;
                        if timers.delack_deadline_us == 0 {
                            timers.delack_deadline_us = now_us.saturating_add(DEFAULT_DELACK_US);
                            self.arm_timer(idx, timers.delack_deadline_us);
                        }
                    }
                }

                if fin_delivered {
                    send_immediate_ack = true;
                    wake_mask |= Readiness::IN | Readiness::RDHUP;
                    match hot.tcp_state() {
                        TcpState::Established | TcpState::SynReceived => {
                            hot.state = TcpState::CloseWait as u8;
                        }
                        TcpState::FinWait1 => {
                            hot.state = TcpState::Closing as u8;
                        }
                        TcpState::FinWait2 => {
                            hot.state = TcpState::TimeWait as u8;
                            timers.timewait_deadline_us =
                                now_us.saturating_add(self.config.timewait_us);
                            timers.rto_deadline_us = 0;
                            self.arm_timer(idx, timers.timewait_deadline_us);
                        }
                        _ => {}
                    }
                }
            } else if !seg_data.is_empty() || seg_fin {
                // Out-of-order segment strictly above rcv_nxt -> buffer & send immediate SACK dupACK!
                self.aux[idx]
                    .ooo
                    .insert(hot.rcv_nxt, seg_seq, seg_data, seg_fin);
                send_immediate_ack = true;
            }

            // Sync receiver SACK blocks into warm column.
            let (rcv_sacks, rcv_cnt) = self.aux[idx].ooo.sack_blocks();
            warm.rcv_sack_blocks = rcv_sacks;
            warm.rcv_sack_count = rcv_cnt;
        }

        // --------------------------------------------------------------------
        // 7. Emit Pending TX Data / Queued FIN / Immediate ACK
        // --------------------------------------------------------------------
        let tx_emitted = self.emit_pending_for_conn(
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

        if send_immediate_ack && !tx_emitted {
            if batch_mode
                && !has_fin
                && self.aux[idx].ooo.is_empty()
                && (opts.opt_flags & OPT_FLAG_QUICKACK) == 0
            {
                // In bulk RX batch mode, coalesce clean in-order ACKs until batch end!
                hot.flags |= HOT_FLAG_NEED_ACK;
                self.mark_tx_pending(idx);
            } else {
                self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                opts.unacked_data_segs = 0;
            }
        } else if tx_emitted {
            opts.unacked_data_segs = 0;
            hot.flags &= !HOT_FLAG_NEED_ACK;
            timers.delack_deadline_us = 0;
        }

        // Persist modified columns (keeping untouched columns clean for snapshot minimal dirty pages!).
        hot.encode(self.hot.row_bytes_mut(idx));
        if warm != orig_warm {
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
        }
        if meta != orig_meta {
            meta.encode(self.buf_meta.row_bytes_mut(idx));
        }
        if timers != orig_timers {
            timers.encode(self.timers.row_bytes_mut(idx));
        }
        if opts != orig_opts {
            opts.encode(self.opts.row_bytes_mut(idx));
        }

        if !wake_mask.is_empty() {
            actions.push_wake(h.wait_token(), wake_mask);
        }

        // If an orphaned (already-closed) socket completed its final transition to `Closed`
        // (e.g. `LastAck` receiving the peer's final ACK), reclaim its slot immediately.
        if hot.tcp_state() == TcpState::Closed && (hot.flags & HOT_FLAG_USER_CLOSED) != 0 {
            self.free_slot(h);
        }

        outcome
    }
}
