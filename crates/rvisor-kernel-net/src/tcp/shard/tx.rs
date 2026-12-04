use super::*;

impl TcpShard {
    // ========================================================================
    // Pending TX Flush & Timer Poll
    // ========================================================================

    /// Flush all queued TX segments and coalesced batch ACKs in this shard.
    pub fn flush_pending_tx(&mut self, now_us: u64, sink: &mut impl TxFrameSink) -> usize {
        self.observe_clock(now_us);
        let mut emitted = 0usize;
        let pending = core::mem::take(&mut self.tx_pending);
        for slot in pending {
            let idx = slot as usize;
            self.tx_queued[idx] = false;
            if (self.read_generation(idx) & 1) == 0 {
                continue;
            }
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            if hot.tcp_state() == TcpState::Closed {
                continue;
            }
            let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            let orig_warm = warm;
            let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
            let orig_meta = meta;
            let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
            let orig_timers = timers;
            let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
            let orig_opts = opts;

            if self.emit_pending_for_conn(
                idx,
                &tuple,
                &mut hot,
                &mut warm,
                &mut meta,
                &mut timers,
                &mut opts,
                now_us,
                sink,
            ) {
                emitted += 1;
                hot.flags &= !HOT_FLAG_NEED_ACK;
                timers.delack_deadline_us = 0;
                opts.unacked_data_segs = 0;
            } else if (hot.flags & HOT_FLAG_NEED_ACK) != 0 {
                self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                hot.flags &= !HOT_FLAG_NEED_ACK;
                timers.delack_deadline_us = 0;
                opts.unacked_data_segs = 0;
                emitted += 1;
            }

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
        }
        emitted
    }

    // ========================================================================
    // Internal TX Emission (Zero-Copy Scatter-Gather + GSO)
    // ========================================================================

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_pending_for_conn(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        meta: &mut BufMetaRow,
        timers: &mut TimersRow,
        opts: &mut TcpOptsRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> bool {
        if !matches!(
            hot.tcp_state(),
            TcpState::Established | TcpState::CloseWait | TcpState::FinWait1
        ) {
            return false;
        }

        let eff_mss = self.effective_mss(tuple, warm, opts);
        let mut emitted_any = false;
        let max_segs = if self.config.gso_enabled { 8 } else { 64 };

        for _ in 0..max_segs {
            let fin_already_sent = (hot.flags & HOT_FLAG_FIN_SENT) != 0;
            let in_flight = hot.snd_nxt.wrapping_sub(hot.snd_una) as usize;
            let tx_len = self.tx_bufs[idx].len();
            let unsent = tx_len.saturating_sub(in_flight);

            // Check if only queued FIN remains to be sent.
            if unsent == 0 {
                if (hot.flags & HOT_FLAG_FIN_QUEUED) != 0 && !fin_already_sent {
                    // Respect cwnd/snd_wnd before sending FIN if data is in flight!
                    let wnd_limit = hot.snd_wnd.min(hot.cwnd) as usize;
                    if in_flight == 0 || in_flight < wnd_limit {
                        let fin_seq = hot.snd_nxt;
                        hot.snd_nxt = hot.snd_nxt.wrapping_add(1);
                        hot.flags |= HOT_FLAG_FIN_SENT;
                        hot.flags &= !HOT_FLAG_FIN_QUEUED;
                        match hot.tcp_state() {
                            TcpState::Established => hot.state = TcpState::FinWait1 as u8,
                            TcpState::CloseWait => hot.state = TcpState::LastAck as u8,
                            _ => {}
                        }
                        self.emit_fin_only(idx, tuple, hot, fin_seq, now_us, sink);
                        if timers.rto_deadline_us == 0 {
                            timers.rto_deadline_us = now_us.saturating_add(hot.rto_us as u64);
                            self.arm_timer(idx, timers.rto_deadline_us);
                        }
                        emitted_any = true;
                    }
                }
                break;
            }

            // Zero-window check -> arm persist timer!
            if hot.snd_wnd == 0 {
                if (warm.warm_flags & WARM_FLAG_PERSIST_ACTIVE) == 0 {
                    warm.warm_flags |= WARM_FLAG_PERSIST_ACTIVE;
                    opts.persist_probes_sent = 0;
                    timers.persist_deadline_us = now_us
                        .saturating_add((hot.rto_us as u64).max(self.config.min_rto_us as u64));
                    self.arm_timer(idx, timers.persist_deadline_us);
                }
                break;
            }

            let pipe_limit = hot.snd_wnd.min(hot.cwnd) as usize;
            // RFC 6675 `pipe`: SACKed bytes have left the network.
            let pipe = in_flight.saturating_sub(self.aux[idx].scoreboard.sacked_bytes() as usize);
            let avail_wnd = (hot.snd_wnd as usize)
                .saturating_sub(in_flight)
                .min((hot.cwnd as usize).saturating_sub(pipe));
            if avail_wnd == 0 {
                break;
            }

            let fin_waiting = (hot.flags & HOT_FLAG_FIN_QUEUED) != 0 && !fin_already_sent;
            let to_send = unsent.min(avail_wnd);

            // TCP_CORK: hold partial segments (< MSS) unless FIN is queued!
            let cork = (opts.opt_flags & OPT_FLAG_CORK) != 0;
            if cork && to_send < (eff_mss as usize) && !fin_waiting {
                break;
            }

            // Nagle's algorithm (RFC 896 / Minshall): hold partial segments if unacked data is in flight!
            let nodelay = (opts.opt_flags & OPT_FLAG_NODELAY) != 0;
            if !nodelay && !cork && to_send < (eff_mss as usize) && in_flight > 0 && !fin_waiting {
                break;
            }

            // Compute actual segment size (single MSS or up to 64 KiB GSO frame).
            let send_len = if self.config.gso_enabled && to_send > (eff_mss as usize) {
                let ip_hdr = if tuple.ip_version == 4 {
                    IPV4_HDR_LEN
                } else {
                    IPV6_HDR_LEN
                };
                let opt_len = if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                    12
                } else {
                    0
                };
                let max_gso =
                    (NIC_MAX_GSO_PAYLOAD_LEN as usize) - ip_hdr - TCP_MIN_HDR_LEN - opt_len;
                let max_multi = (max_gso / (eff_mss as usize)).max(1) * (eff_mss as usize);
                to_send.min(max_multi)
            } else {
                // PLPMTUD probe sizing ONLY when no probe is in flight AND enough data exists!
                let mut seg_len = to_send.min(eff_mss as usize);
                if self.config.enable_plpmtud
                    && warm.plpmtu_state == rack::PLPMTUD_STATE_SEARCHING
                    && warm.plpmtu_probe_size == 0
                {
                    let max_mss = if self.aux[idx].plpmtu_ceiling_mss > 0 {
                        self.aux[idx]
                            .plpmtu_ceiling_mss
                            .min(tuple.local_mss.min(tuple.remote_mss))
                    } else {
                        tuple.local_mss.min(tuple.remote_mss)
                    };
                    if let Some(probe) = rack::next_plpmtu_probe_mss(warm, eff_mss as u16, max_mss)
                    {
                        if to_send >= (probe as usize) {
                            seg_len = probe as usize;
                            self.aux[idx].plpmtu_probe_end_seq =
                                Some(hot.snd_nxt.wrapping_add(probe as u32));
                        } else {
                            // Not enough data to send a full probe yet -> cancel probe mark.
                            warm.plpmtu_probe_size = 0;
                        }
                    }
                }
                seg_len
            };

            let seq = hot.snd_nxt;
            let include_fin =
                fin_waiting && send_len == unsent && (in_flight + send_len) < pipe_limit;

            hot.snd_nxt = hot
                .snd_nxt
                .wrapping_add(send_len as u32)
                .wrapping_add(u32::from(include_fin));
            if include_fin {
                hot.flags |= HOT_FLAG_FIN_SENT;
                hot.flags &= !HOT_FLAG_FIN_QUEUED;
                match hot.tcp_state() {
                    TcpState::Established => hot.state = TcpState::FinWait1 as u8,
                    TcpState::CloseWait => hot.state = TcpState::LastAck as u8,
                    _ => {}
                }
            }

            let ok = self.emit_data_segment(
                idx,
                tuple,
                hot,
                warm,
                meta,
                seq,
                in_flight,
                send_len,
                eff_mss,
                include_fin,
                now_us,
                false,
                sink,
            );
            if !ok {
                // Sink backpressure: roll back snd_nxt and queue for later drain!
                hot.snd_nxt = seq;
                if include_fin {
                    hot.flags &= !HOT_FLAG_FIN_SENT;
                    hot.flags |= HOT_FLAG_FIN_QUEUED;
                }
                self.mark_tx_pending(idx);
                break;
            }

            if timers.rto_deadline_us == 0 {
                timers.rto_deadline_us = now_us.saturating_add(hot.rto_us as u64);
                self.arm_timer(idx, timers.rto_deadline_us);
            }
            if opts.user_timeout_ms > 0 && timers.user_timeout_start_us == 0 {
                timers.user_timeout_start_us = now_us;
                self.arm_timer(idx, user_timeout_deadline_us(timers, opts));
            }
            if self.config.enable_tlp && !self.tlp_blocked(idx, hot) {
                let flight = hot.snd_nxt.wrapping_sub(hot.snd_una);
                timers.tlp_deadline_us = SentSegTracker::compute_tlp_deadline(
                    hot,
                    warm,
                    flight,
                    eff_mss,
                    timers.rto_deadline_us,
                    now_us,
                );
                if timers.tlp_deadline_us > 0 {
                    self.arm_timer(idx, timers.tlp_deadline_us);
                }
            }
            emitted_any = true;
        }

        emitted_any
    }

    /// RFC 8985 §7.2 / §8: no PTO in recovery, once data is SACKed, or beside the reorder timer.
    #[inline]
    pub(super) fn tlp_blocked(&self, idx: usize, hot: &TcpHotRow) -> bool {
        (hot.flags & HOT_FLAG_IN_RECOVERY) != 0
            || !self.aux[idx].scoreboard.is_empty()
            || self.aux[idx].rack_reo_deadline_us > 0
    }

    #[cold]
    #[inline(never)]
    pub(super) fn enter_fast_recovery(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        eff_mss: u32,
        now_us: u64,
    ) {
        hot.flags |= HOT_FLAG_IN_RECOVERY;
        hot.ca_state = CaState::Recovery as u8;
        warm.recover_seq = hot.snd_nxt;
        self.aux[idx].recovery_tsval = self.current_tsval(idx, hot, now_us);
        self.aux[idx].undo_retrans = 0;
        self.aux[idx].high_rxt = hot.snd_una;
        self.aux[idx].prr = Prr {
            recover_fs: hot.snd_nxt.wrapping_sub(hot.snd_una),
            ..Prr::default()
        };
        self.aux[idx].hystart = None;
        congestion::on_loss(
            CongestionAlgo::from_u8(tuple.cc_algo),
            hot,
            warm,
            eff_mss,
            now_us,
            &mut self.aux[idx].prior_cc,
        );
        self.record_loss_event(idx, LossEventKind::FastRecovery, hot, now_us);
    }

    /// Linux `tcp_disordered_ack`: a duplicate pure ACK that changes no window and is no older
    /// than an RTO was only overtaken by a later segment, so PAWS lets it through.
    #[cold]
    pub(super) fn paws_disordered_ack(
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        seg: &ParsedTcpSegment<'_>,
        tsval: u32,
    ) -> bool {
        let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tuple.snd_wscale
        } else {
            0
        };
        let may_update_window = seq_gt(seg.ack, hot.snd_una)
            || seq_gt(seg.seq, hot.snd_wl1)
            || (seg.seq == hot.snd_wl1 && (u32::from(seg.window) << shift) > hot.snd_wnd);
        (seg.flags & TCP_ACK) != 0
            && seg.seg_len() == 0
            && seg.seq == hot.rcv_nxt
            && seg.ack == hot.snd_una
            && !may_update_window
            && hot.ts_recent.wrapping_sub(tsval) <= hot.rto_us / 1_000
    }

    /// RFC 6675 `HighRxt`; a value outside `[snd_una, snd_nxt]` is stale.
    #[inline]
    pub(super) fn high_rxt(&self, idx: usize, hot: &TcpHotRow) -> u32 {
        let h = self.aux[idx].high_rxt;
        if seq_gt(h, hot.snd_una) && seq_le(h, hot.snd_nxt) {
            h
        } else {
            hot.snd_una
        }
    }

    #[cold]
    #[inline(never)]
    pub(super) fn record_loss_event(
        &mut self,
        idx: usize,
        kind: LossEventKind,
        hot: &TcpHotRow,
        now_us: u64,
    ) {
        match kind {
            LossEventKind::FastRecovery => self.recovery.fast_recoveries += 1,
            LossEventKind::Rto => self.recovery.rtos += 1,
            LossEventKind::Undo => self.recovery.undos += 1,
            LossEventKind::Exit => {}
        }
        if let Some(trace) = &mut self.loss_trace {
            let aux = &self.aux[idx];
            trace.push(LossEvent {
                at_us: now_us,
                slot: idx as u32,
                kind,
                cwnd: hot.cwnd,
                ssthresh: hot.ssthresh,
                flight: hot.snd_nxt.wrapping_sub(hot.snd_una),
                sacked: aux.scoreboard.sacked_bytes(),
                retransmits: aux.retransmits_total,
            });
        }
    }

    /// Starts (or stops and clears) recording every [`LossEvent`] of this shard.
    pub fn set_loss_trace(&mut self, on: bool) {
        self.loss_trace = on.then(Vec::new);
    }

    pub fn take_loss_trace(&mut self) -> Vec<LossEvent> {
        self.loss_trace
            .as_mut()
            .map(core::mem::take)
            .unwrap_or_default()
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn retransmit_range(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        meta: &mut BufMetaRow,
        (start, end): (u32, u32),
        eff_mss: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        let len = end.wrapping_sub(start) as usize;
        let off = start.wrapping_sub(hot.snd_una) as usize;
        if len == 0 || off + len > self.tx_bufs[idx].len() {
            return;
        }
        self.emit_data_segment(
            idx, tuple, hot, warm, meta, start, off, len, eff_mss, false, now_us, true, sink,
        );
        // A RACK loss above unretransmitted holes leaves them to the SACK rules below HighRxt.
        let high_rxt = self.high_rxt(idx, hot);
        if seq_gt(end, high_rxt)
            && self.aux[idx]
                .scoreboard
                .first_unsacked(high_rxt, start, 1)
                .is_none()
        {
            self.aux[idx].high_rxt = end;
        }
        self.aux[idx].retransmits_total += 1;
        self.aux[idx].undo_retrans += 1;
    }

    /// RFC 6937 PRR on an ACK in fast recovery.
    pub(super) fn reduce_cwnd(
        &mut self,
        idx: usize,
        hot: &mut TcpHotRow,
        acked: u32,
        sacked_before: u32,
        eff_mss: u32,
    ) {
        let sacked = self.aux[idx].scoreboard.sacked_bytes();
        let delivered = (acked + sacked).saturating_sub(sacked_before);
        let pipe = hot.snd_nxt.wrapping_sub(hot.snd_una).saturating_sub(sacked);
        hot.cwnd = self.aux[idx]
            .prr
            .cwnd(delivered, pipe, hot.ssthresh, eff_mss);
    }

    /// After an RTO: the next unSACKed segments above `HighRxt` and below the recovery point,
    /// while what was retransmitted and is not yet acknowledged fits in `cwnd`.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn retransmit_go_back_n(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        meta: &mut BufMetaRow,
        eff_mss: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        for _ in 0..64 {
            let from = self.high_rxt(idx, hot);
            if from.wrapping_sub(hot.snd_una) >= hot.cwnd {
                break;
            }
            let Some(range) =
                self.aux[idx]
                    .scoreboard
                    .first_unsacked(from, warm.recover_seq, eff_mss)
            else {
                break;
            };
            self.retransmit_range(idx, tuple, hot, warm, meta, range, eff_mss, now_us, sink);
            if !seq_gt(self.high_rxt(idx, hot), from) {
                break;
            }
        }
    }

    /// Zero-copy scatter-gather data segment serializer writing directly from `ExtentRingBuf`
    /// into `sink`'s TX slice with zero intermediate `Vec` allocations or scratch copies!
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_data_segment(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        meta: &mut BufMetaRow,
        seq: u32,
        tx_offset: usize,
        payload_len: usize,
        eff_mss: u32,
        include_fin: bool,
        now_us: u64,
        is_retransmit: bool,
        sink: &mut impl TxFrameSink,
    ) -> bool {
        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }

        let mut flags = TCP_ACK;
        if payload_len > 0 && tx_offset + payload_len == self.tx_bufs[idx].len() {
            flags |= TCP_PSH;
        }
        if include_fin {
            flags |= TCP_FIN;
        }
        if (warm.warm_flags & WARM_FLAG_ECN_CWR_NEEDED) != 0 {
            flags |= TCP_CWR;
            warm.warm_flags &= !WARM_FLAG_ECN_CWR_NEEDED;
            if let Some(v2) = &mut self.ecn_v2 {
                let mut ecn_row = EcnTelemetryV2Row::decode(v2.row_bytes(idx));
                ecn_row.cwr_sent = ecn_row.cwr_sent.saturating_add(1);
                ecn_row.encode(v2.row_bytes_mut(idx));
            }
        }
        if (warm.warm_flags & WARM_FLAG_ECN_ECHO) != 0 {
            flags |= TCP_ECE;
        }

        let adv_wnd = self.advertised_window_field(tuple, hot, meta);
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let dscp_ecn = if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 && !is_retransmit {
            0x02 // ECT(0)
        } else {
            0
        };

        let total_len = tcp_packet_len(tuple.ip_version, &opts, payload_len);
        let is_gso = self.config.gso_enabled && payload_len > (eff_mss as usize);

        let mut nic_flags = 0u16;
        if self.config.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        if (tuple.flags & TUPLE_FLAG_DEDICATED_INGRESS) != 0 {
            nic_flags |= NIC_FLAG_DEDICATED_INGRESS;
        } else if (tuple.flags & TUPLE_FLAG_LOOPBACK) == 0 {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        let gso_mss = if is_gso {
            nic_flags |= NIC_FLAG_GSO;
            eff_mss as u16
        } else {
            0
        };
        let frame_meta = NicFrameMeta::new(nic_flags, gso_mss, total_len as u32);
        let tx_params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq,
            ack: hot.rcv_nxt,
            flags,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn,
            options: &opts,
            csum: self.config.checksum,
        };

        let tx_buf = &self.tx_bufs[idx];
        let ok = sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_from_extents(dst, &tx_params, tx_buf, tx_offset, payload_len);
        });
        if !ok {
            return false;
        }

        hot.last_ack_sent = hot.rcv_nxt;
        self.aux[idx].prr.out = self.aux[idx].prr.out.wrapping_add(payload_len as u32);
        self.aux[idx].last_data_sent_us = now_us;
        self.aux[idx].last_ack_sent_us = now_us;
        if self.config.enable_rack && payload_len > 0 {
            self.aux[idx].sent.record_sent(
                seq,
                seq.wrapping_add(payload_len as u32),
                now_us,
                is_retransmit,
            );
        }
        if self.config.hystart_min_rtt_thresh_us > 0
            && !is_retransmit
            && payload_len > 0
            && hot.cwnd < hot.ssthresh
            && hot.cwnd < meta.max_snd_wnd
            && (hot.flags & HOT_FLAG_IN_RECOVERY) == 0
        {
            let hs = self.aux[idx]
                .hystart
                .get_or_insert_with(|| Box::new(HyStartState::default()));
            hs.record_send(seq.wrapping_add(payload_len as u32), hot.cwnd, now_us);
        }

        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_out += 1;
        stats.bytes_out += payload_len as u64;
        stats.encode(self.stats.row_bytes_mut(idx));
        true
    }

    pub(super) fn emit_syn(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        now_us: u64,
        is_syn_ack: bool,
        sink: &mut impl TxFrameSink,
    ) {
        let opts = TcpOptions {
            mss: Some(tuple.local_mss),
            window_scale: if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                Some(tuple.rcv_wscale)
            } else {
                None
            },
            sack_permitted: (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0,
            timestamp: if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                Some((
                    self.current_tsval(idx, hot, now_us),
                    if is_syn_ack { hot.ts_recent } else { 0 },
                ))
            } else {
                None
            },
            ..Default::default()
        };

        let mut flags = TCP_SYN;
        if is_syn_ack {
            flags |= TCP_ACK;
            if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 {
                flags |= TCP_ECE;
            }
        } else if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 {
            flags |= TCP_ECE | TCP_CWR;
        }

        // RFC 7323 §2.2: SYN and SYN-ACK window field MUST NOT be scaled!
        let unscaled_wnd = hot.rcv_wnd.min(u16::MAX as u32) as u16;
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);

        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: tuple.iss,
            ack: if is_syn_ack { hot.rcv_nxt } else { 0 },
            flags,
            window: unscaled_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_out += 1;
        stats.encode(self.stats.row_bytes_mut(idx));
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_ack(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        meta: &mut BufMetaRow,
        timers: &mut TimersRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }
        if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
            let max_blocks = if opts.timestamp.is_some() { 3 } else { 4 };
            let (blocks, count) = self.aux[idx].ooo.build_sack_option(max_blocks);
            opts.sack_blocks = blocks;
            opts.sack_count = count;
        }

        let adv_wnd = self.advertised_window_field(tuple, hot, meta);
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);

        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: hot.snd_nxt,
            ack: hot.rcv_nxt,
            flags: TCP_ACK,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
        hot.last_ack_sent = hot.rcv_nxt;
        hot.flags &= !HOT_FLAG_NEED_ACK;
        timers.delack_deadline_us = 0;
        self.aux[idx].last_ack_sent_us = now_us;

        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_out += 1;
        stats.encode(self.stats.row_bytes_mut(idx));
    }

    pub(super) fn emit_fin_only(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        fin_seq: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }
        let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tuple.rcv_wscale
        } else {
            0
        };
        let adv_wnd = (hot.rcv_wnd >> shift).min(u16::MAX as u32) as u16;
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);

        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: fin_seq,
            ack: hot.rcv_nxt,
            flags: TCP_FIN | TCP_ACK,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_out += 1;
        stats.encode(self.stats.row_bytes_mut(idx));
    }

    pub(super) fn emit_zero_window_probe(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        // Send 1-byte zero-window probe at snd_una (if buffered) or 0-byte at snd_una - 1.
        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }
        let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tuple.rcv_wscale
        } else {
            0
        };
        let adv_wnd = (hot.rcv_wnd >> shift).min(u16::MAX as u32) as u16;
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let probe_seq = hot.snd_una.wrapping_sub(1);
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);
        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: probe_seq,
            ack: hot.rcv_nxt,
            flags: TCP_ACK,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
    }

    pub(super) fn emit_keepalive_probe(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        self.emit_zero_window_probe(idx, tuple, hot, now_us, sink);
    }

    /// RFC 5961 §7 per-second challenge-ACK token bucket using the stack's deterministic clock.
    #[inline]
    pub(super) fn consume_challenge_ack_budget(&mut self, now_us: u64) -> bool {
        let sec = now_us / 1_000_000;
        if sec != self.challenge_ack_epoch_sec {
            self.challenge_ack_epoch_sec = sec;
            self.challenge_ack_count_in_sec = 0;
        }
        if self.challenge_ack_count_in_sec >= self.config.challenge_ack_limit {
            self.challenge_acks_suppressed += 1;
            return false;
        }
        self.challenge_ack_count_in_sec += 1;
        self.challenge_acks_sent += 1;
        true
    }

    pub(super) fn maybe_send_challenge_ack(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        if !self.consume_challenge_ack_budget(now_us) {
            return;
        }

        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }
        let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tuple.rcv_wscale
        } else {
            0
        };
        let adv_wnd = (hot.rcv_wnd >> shift).min(u16::MAX as u32) as u16;
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);
        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: hot.snd_nxt,
            ack: hot.rcv_nxt,
            flags: TCP_ACK,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn emit_stateless_rst(
        &self,
        src_ip: &IpAddrBytes,
        dst_ip: &IpAddrBytes,
        src_port: u16,
        dst_port: u16,
        seq: u32,
        ack: u32,
        with_ack: bool,
        sink: &mut impl TxFrameSink,
    ) {
        let opts = TcpOptions::default();
        let total_len = tcp_packet_len(src_ip.version, &opts, 0);
        let mut nic_flags = 0u16;
        if self.config.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        if !(src_ip.is_loopback() && dst_ip.is_loopback()) {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        let frame_meta = NicFrameMeta::new(nic_flags, 0, total_len as u32);
        let params = TcpTxParams {
            src_ip,
            dst_ip,
            src_port,
            dst_port,
            seq,
            ack: if with_ack { ack } else { 0 },
            flags: if with_ack { TCP_RST | TCP_ACK } else { TCP_RST },
            window: 0,
            ipv4_id: 0,
            ttl: 64,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
    }
}
