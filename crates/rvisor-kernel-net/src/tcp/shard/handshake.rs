use super::*;

impl TcpShard {
    /// Directly insert a pre-established connection (used by benchmarks and loopback tests).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_established(
        &mut self,
        local_ip: IpAddrBytes,
        local_port: u16,
        remote_ip: IpAddrBytes,
        remote_port: u16,
        iss: u32,
        irs: u32,
        sandbox_epoch: SandboxEpoch,
        now_us: u64,
    ) -> ConnHandle {
        self.observe_clock(now_us);
        let rcv_cap = self.config.default_rcvbuf;
        let snd_cap = self.config.default_sndbuf;
        let h = self.alloc_slot(rcv_cap, snd_cap);
        let idx = h.index as usize;
        let local_mss = self.calc_local_mss(local_ip.version, 0);
        let wscale = if self.config.enable_window_scaling {
            self.config.rcv_wscale(rcv_cap, 0)
        } else {
            0
        };

        let mut flags = 0u16;
        if self.config.enable_sack {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if self.config.enable_timestamps {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        if self.config.enable_window_scaling {
            flags |= TUPLE_FLAG_WSCALE_ENABLED;
        }
        if local_ip.is_loopback() && remote_ip.is_loopback() {
            flags |= TUPLE_FLAG_LOOPBACK;
        }

        let tuple = ConnTupleRow {
            ip_version: local_ip.version,
            snd_wscale: wscale,
            rcv_wscale: wscale,
            domain: if local_ip.version == 4 { 2 } else { 10 },
            local_port,
            remote_port,
            local_mss,
            remote_mss: local_mss,
            flags,
            cc_algo: self.config.default_cc as u8,
            ttl: 64,
            local_ip: local_ip.bytes,
            remote_ip: remote_ip.bytes,
            sandbox_epoch: sandbox_epoch.raw(),
            listener_id: 0,
            iss,
        };
        tuple.encode(self.tuples.row_bytes_mut(idx));

        let eff_mss = (local_mss as u32)
            .saturating_sub(if self.config.enable_timestamps { 12 } else { 0 })
            .max(64);
        let init_cwnd = INITIAL_CWND_SEGS
            .saturating_mul(eff_mss)
            .max(snd_cap.min(10 * eff_mss));
        let hot = TcpHotRow {
            state: TcpState::Established as u8,
            flags: 0,
            dup_acks: 0,
            ca_state: CaState::Open as u8,
            snd_una: iss,
            snd_nxt: iss,
            snd_wnd: rcv_cap,
            snd_wl1: irs,
            snd_wl2: iss,
            rcv_nxt: irs,
            rcv_wnd: rcv_cap,
            ts_recent: 0,
            last_ack_sent: irs,
            cwnd: init_cwnd,
            ssthresh: u32::MAX / 2,
            srtt_us: 20_000,
            rttvar_us: 10_000,
            rto_us: self.config.min_rto_us,
            ts_offset: (idx as u32).wrapping_mul(17),
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let meta = BufMetaRow {
            rx_len: 0,
            rx_cap: rcv_cap,
            tx_len: 0,
            tx_cap: snd_cap,
            max_snd_wnd: rcv_cap,
            rcv_auto_target: rcv_cap,
            last_error: 0,
            rcv_max_adv_edge: irs.wrapping_add(rcv_cap),
        };
        meta.encode(self.buf_meta.row_bytes_mut(idx));

        self.aux[idx].scoreboard = SackScoreboard::new(eff_mss);
        self.aux[idx].last_ts_update_us = now_us;

        self.flow_map.insert(
            FlowKey::new(&local_ip, local_port, &remote_ip, remote_port),
            h,
        );
        self.register_local_port(local_port, h.index);
        h
    }

    /// Initiate an active TCP open (`connect`): transitions to `SynSent` and emits initial `SYN`.
    #[allow(clippy::too_many_arguments)]
    pub fn initiate_connect(
        &mut self,
        h: ConnHandle,
        local_ip: IpAddrBytes,
        local_port: u16,
        remote_ip: IpAddrBytes,
        remote_port: u16,
        domain: u8,
        sandbox_epoch: SandboxEpoch,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<(), Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let prev_state = TcpHotRow::decode(self.hot.row_bytes(idx)).tcp_state();
        match prev_state {
            TcpState::Closed => {}
            TcpState::SynSent | TcpState::SynReceived => return Err(Errno::EALREADY),
            _ => return Err(Errno::EISCONN),
        }

        let iss = self.gen_isn(now_us);
        let rcv_cap = self.rx_bufs[idx].capacity() as u32;
        let local_mss = self.calc_local_mss(local_ip.version, opts.maxseg_override);
        let rcv_wscale = if self.config.enable_window_scaling {
            self.config.rcv_wscale(rcv_cap, opts.opt_flags)
        } else {
            0
        };

        let mut flags = tuple.flags & TUPLE_FLAG_V6ONLY;
        if self.config.enable_sack {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if self.config.enable_timestamps {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        if self.config.enable_window_scaling {
            flags |= TUPLE_FLAG_WSCALE_ENABLED;
        }
        if self.config.enable_ecn {
            flags |= TUPLE_FLAG_ECN_NEGOTIATED;
        }
        if local_ip.is_loopback() && remote_ip.is_loopback() {
            flags |= TUPLE_FLAG_LOOPBACK;
        }

        tuple.ip_version = local_ip.version;
        tuple.domain = domain;
        tuple.local_ip = local_ip.bytes;
        tuple.remote_ip = remote_ip.bytes;
        tuple.local_port = local_port;
        tuple.remote_port = remote_port;
        tuple.local_mss = local_mss;
        tuple.remote_mss = 536;
        tuple.rcv_wscale = rcv_wscale;
        tuple.snd_wscale = 0;
        tuple.flags = flags;
        if tuple.ttl == 0 {
            tuple.ttl = 64;
        }
        tuple.sandbox_epoch = sandbox_epoch.raw();
        tuple.iss = iss;
        tuple.encode(self.tuples.row_bytes_mut(idx));

        let ts_offset = (iss ^ (idx as u32).wrapping_mul(0x9e37)) & 0x00ff_ffff;
        let hot = TcpHotRow {
            state: TcpState::SynSent as u8,
            flags: 0,
            dup_acks: 0,
            ca_state: CaState::Open as u8,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            snd_wnd: 0,
            snd_wl1: 0,
            snd_wl2: iss,
            rcv_nxt: 0,
            rcv_wnd: rcv_cap,
            ts_recent: 0,
            last_ack_sent: 0,
            cwnd: INITIAL_CWND_SEGS.saturating_mul(local_mss as u32),
            ssthresh: u32::MAX / 2,
            srtt_us: 0,
            rttvar_us: 0,
            rto_us: DEFAULT_INITIAL_RTO_US,
            ts_offset,
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        timers.rto_deadline_us = now_us.saturating_add(DEFAULT_INITIAL_RTO_US as u64);
        timers.last_activity_us = now_us;
        if opts.user_timeout_ms > 0 {
            timers.user_timeout_start_us = now_us;
        }
        timers.encode(self.timers.row_bytes_mut(idx));
        self.arm_timer(idx, self.slot_deadline_us(idx).unwrap_or(0));

        self.flow_map.insert(
            FlowKey::new(&local_ip, local_port, &remote_ip, remote_port),
            h,
        );
        self.register_local_port(local_port, h.index);

        self.emit_syn(idx, &tuple, &hot, now_us, false, sink);
        Ok(())
    }

    /// Create a passive child connection upon receiving a `SYN` on a listener (`SynReceived`)
    /// and emit `SYN|ACK`.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_passive_syn(
        &mut self,
        listener_id: u32,
        domain: u8,
        seg: &ParsedTcpSegment<'_>,
        listener_opts: TcpOptsRow,
        listener_rcvbuf: u32,
        listener_sndbuf: u32,
        listener_cc: CongestionAlgo,
        dedicated_ingress: bool,
        sandbox_epoch: SandboxEpoch,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> ConnHandle {
        self.observe_clock(now_us);
        let h = self.alloc_slot(listener_rcvbuf, listener_sndbuf);
        let idx = h.index as usize;
        let iss = self.gen_isn(now_us);
        let irs = seg.seq;
        let local_mss = self.calc_local_mss(seg.dst_ip.version, listener_opts.maxseg_override);
        let peer_mss = seg.options.mss.unwrap_or(536).max(88);

        let wscale_neg = self.config.enable_window_scaling && seg.options.window_scale.is_some();
        let sack_neg = self.config.enable_sack && seg.options.sack_permitted;
        let ts_neg = self.config.enable_timestamps && seg.options.timestamp.is_some();
        let ecn_neg =
            self.config.enable_ecn && (seg.flags & (TCP_ECE | TCP_CWR)) == (TCP_ECE | TCP_CWR);

        let rcv_wscale = if wscale_neg {
            self.config
                .rcv_wscale(listener_rcvbuf, listener_opts.opt_flags)
        } else {
            0
        };
        let snd_wscale = if wscale_neg {
            seg.options.window_scale.unwrap_or(0).min(14)
        } else {
            0
        };

        let mut flags = TUPLE_FLAG_PASSIVE_OPEN;
        if sack_neg {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if ts_neg {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        if wscale_neg {
            flags |= TUPLE_FLAG_WSCALE_ENABLED;
        }
        if ecn_neg {
            flags |= TUPLE_FLAG_ECN_NEGOTIATED;
        }
        if dedicated_ingress {
            flags |= TUPLE_FLAG_DEDICATED_INGRESS;
        }
        if seg.dst_ip.is_loopback() && seg.src_ip.is_loopback() {
            flags |= TUPLE_FLAG_LOOPBACK;
        }

        let tuple = ConnTupleRow {
            ip_version: seg.dst_ip.version,
            snd_wscale,
            rcv_wscale,
            domain,
            local_port: seg.dst_port,
            remote_port: seg.src_port,
            local_mss,
            remote_mss: peer_mss,
            flags,
            cc_algo: listener_cc as u8,
            ttl: 64,
            local_ip: seg.dst_ip.bytes,
            remote_ip: seg.src_ip.bytes,
            sandbox_epoch: sandbox_epoch.raw(),
            listener_id,
            iss,
        };
        tuple.encode(self.tuples.row_bytes_mut(idx));
        listener_opts.encode(self.opts.row_bytes_mut(idx));

        let eff_mss = (local_mss.min(peer_mss) as u32)
            .saturating_sub(if ts_neg { 12 } else { 0 })
            .max(64);
        let ts_recent = seg.options.timestamp.map(|(v, _)| v).unwrap_or(0);
        let rcv_nxt = irs.wrapping_add(1);
        let ts_offset = (iss ^ (idx as u32).wrapping_mul(0x517c)) & 0x00ff_ffff;

        let hot = TcpHotRow {
            state: TcpState::SynReceived as u8,
            flags: 0,
            dup_acks: 0,
            ca_state: CaState::Open as u8,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            // RFC 7323 §2.2: SYN window is NEVER scaled.
            snd_wnd: seg.window as u32,
            snd_wl1: irs,
            snd_wl2: iss,
            rcv_nxt,
            rcv_wnd: listener_rcvbuf,
            ts_recent,
            last_ack_sent: rcv_nxt,
            cwnd: INITIAL_CWND_SEGS.saturating_mul(eff_mss),
            ssthresh: u32::MAX / 2,
            srtt_us: 0,
            rttvar_us: 0,
            rto_us: DEFAULT_INITIAL_RTO_US,
            ts_offset,
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let meta = BufMetaRow {
            rx_len: 0,
            rx_cap: listener_rcvbuf,
            tx_len: 0,
            tx_cap: listener_sndbuf,
            max_snd_wnd: seg.window as u32,
            rcv_auto_target: listener_rcvbuf,
            last_error: 0,
            rcv_max_adv_edge: rcv_nxt.wrapping_add(listener_rcvbuf),
        };
        meta.encode(self.buf_meta.row_bytes_mut(idx));

        let timers = TimersRow {
            rto_deadline_us: now_us.saturating_add(DEFAULT_INITIAL_RTO_US as u64),
            last_activity_us: now_us,
            ..TimersRow::default()
        };
        timers.encode(self.timers.row_bytes_mut(idx));
        self.arm_timer(idx, timers.rto_deadline_us);

        self.aux[idx].scoreboard = SackScoreboard::new(eff_mss);
        self.aux[idx].last_ts_update_us = now_us;
        if listener_opts.defer_accept_secs > 0 {
            self.aux[idx].deferred_accept_waiting = true;
        }

        self.flow_map.insert(
            FlowKey::new(&seg.dst_ip, seg.dst_port, &seg.src_ip, seg.src_port),
            h,
        );
        self.register_local_port(seg.dst_port, h.index);

        self.emit_syn(idx, &tuple, &hot, now_us, true, sink);
        h
    }

    /// Reconstruct an already-established passive child from a verified stateless SYN cookie ACK.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_syn_cookie_ack(
        &mut self,
        listener_id: u32,
        domain: u8,
        seg: &ParsedTcpSegment<'_>,
        peer_mss: u16,
        snd_wscale: Option<u8>,
        sack_permitted: bool,
        ts_enabled: bool,
        listener_opts: TcpOptsRow,
        listener_rcvbuf: u32,
        listener_sndbuf: u32,
        listener_cc: CongestionAlgo,
        dedicated_ingress: bool,
        sandbox_epoch: SandboxEpoch,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> ConnHandle {
        self.observe_clock(now_us);
        let h = self.alloc_slot(listener_rcvbuf, listener_sndbuf);
        let idx = h.index as usize;
        let iss = seg.ack.wrapping_sub(1);
        let local_mss = self.calc_local_mss(seg.dst_ip.version, listener_opts.maxseg_override);
        let wscale_neg = self.config.enable_window_scaling && snd_wscale.is_some();
        let rcv_wscale = if wscale_neg {
            self.config
                .rcv_wscale(listener_rcvbuf, listener_opts.opt_flags)
        } else {
            0
        };
        let peer_ws = snd_wscale.unwrap_or(0).min(14);

        let mut flags = TUPLE_FLAG_PASSIVE_OPEN | TUPLE_FLAG_SYN_COOKIE_BORN;
        if sack_permitted && self.config.enable_sack {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if ts_enabled && self.config.enable_timestamps {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        if wscale_neg {
            flags |= TUPLE_FLAG_WSCALE_ENABLED;
        }
        if dedicated_ingress {
            flags |= TUPLE_FLAG_DEDICATED_INGRESS;
        }
        if seg.dst_ip.is_loopback() && seg.src_ip.is_loopback() {
            flags |= TUPLE_FLAG_LOOPBACK;
        }

        let tuple = ConnTupleRow {
            ip_version: seg.dst_ip.version,
            snd_wscale: peer_ws,
            rcv_wscale,
            domain,
            local_port: seg.dst_port,
            remote_port: seg.src_port,
            local_mss,
            remote_mss: peer_mss,
            flags,
            cc_algo: listener_cc as u8,
            ttl: 64,
            local_ip: seg.dst_ip.bytes,
            remote_ip: seg.src_ip.bytes,
            sandbox_epoch: sandbox_epoch.raw(),
            listener_id,
            iss,
        };
        tuple.encode(self.tuples.row_bytes_mut(idx));
        listener_opts.encode(self.opts.row_bytes_mut(idx));

        let eff_mss = (local_mss.min(peer_mss) as u32)
            .saturating_sub(if (flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                12
            } else {
                0
            })
            .max(64);
        let scaled_wnd = (seg.window as u32) << (if wscale_neg { peer_ws } else { 0 });
        let ts_recent = seg.options.timestamp.map(|(v, _)| v).unwrap_or(0);

        let hot = TcpHotRow {
            state: TcpState::Established as u8,
            flags: 0,
            dup_acks: 0,
            ca_state: CaState::Open as u8,
            snd_una: seg.ack,
            snd_nxt: seg.ack,
            snd_wnd: scaled_wnd,
            snd_wl1: seg.seq,
            snd_wl2: seg.ack,
            rcv_nxt: seg.seq,
            rcv_wnd: listener_rcvbuf,
            ts_recent,
            last_ack_sent: seg.seq,
            cwnd: INITIAL_CWND_SEGS.saturating_mul(eff_mss),
            ssthresh: u32::MAX / 2,
            srtt_us: 20_000,
            rttvar_us: 10_000,
            rto_us: self.config.min_rto_us,
            ts_offset: 0,
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let meta = BufMetaRow {
            rx_len: 0,
            rx_cap: listener_rcvbuf,
            tx_len: 0,
            tx_cap: listener_sndbuf,
            max_snd_wnd: scaled_wnd,
            rcv_auto_target: listener_rcvbuf,
            last_error: 0,
            rcv_max_adv_edge: seg.seq.wrapping_add(listener_rcvbuf),
        };
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        self.aux[idx].scoreboard = SackScoreboard::new(eff_mss);
        self.aux[idx].last_ts_update_us = now_us;

        self.flow_map.insert(
            FlowKey::new(&seg.dst_ip, seg.dst_port, &seg.src_ip, seg.src_port),
            h,
        );
        self.register_local_port(seg.dst_port, h.index);

        // If the completing ACK also carried payload or FIN, process it immediately.
        if !seg.payload.is_empty() || (seg.flags & TCP_FIN) != 0 {
            let _ = self.process_for_handle(h, seg, now_us, sink, actions, false);
        }
        h
    }

    // ========================================================================
    // Inbound Segment Processing (RFC 9293 + 7323 + 5961 + 2018/6675 + 8985)
    // ========================================================================

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_segment_syn_sent(
        &mut self,
        h: ConnHandle,
        tuple: &mut ConnTupleRow,
        hot: &mut TcpHotRow,
        seg: &ParsedTcpSegment<'_>,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> SegmentOutcome {
        let idx = h.index as usize;
        let has_ack = (seg.flags & TCP_ACK) != 0;
        let has_rst = (seg.flags & TCP_RST) != 0;
        let has_syn = (seg.flags & TCP_SYN) != 0;

        if has_ack && (seq_le(seg.ack, tuple.iss) || seq_gt(seg.ack, hot.snd_nxt)) {
            if !has_rst {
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
            }
            return SegmentOutcome::Handled;
        }

        if has_rst {
            if has_ack {
                let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
                let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
                self.abort_connection_locked(
                    h,
                    tuple,
                    hot,
                    &mut meta,
                    &mut timers,
                    Errno::ECONNREFUSED.0,
                    actions,
                );
            }
            return SegmentOutcome::Handled;
        }

        if !has_syn {
            return SegmentOutcome::Handled;
        }

        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));

        // Negotiate SYN options.
        let peer_mss = seg.options.mss.unwrap_or(536).max(88);
        tuple.remote_mss = peer_mss;
        if !seg.options.sack_permitted {
            tuple.flags &= !TUPLE_FLAG_SACK_PERM;
        }
        if seg.options.timestamp.is_none() {
            tuple.flags &= !TUPLE_FLAG_TS_ENABLED;
        } else if let Some((tsval, _)) = seg.options.timestamp {
            hot.ts_recent = tsval;
            self.aux[idx].last_ts_update_us = now_us;
        }
        if let Some(ws) = seg.options.window_scale {
            if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                tuple.snd_wscale = ws.min(14);
            }
        } else {
            tuple.flags &= !TUPLE_FLAG_WSCALE_ENABLED;
            tuple.snd_wscale = 0;
            tuple.rcv_wscale = 0;
        }
        if (seg.flags & TCP_ECE) == 0 {
            tuple.flags &= !TUPLE_FLAG_ECN_NEGOTIATED;
        }
        tuple.encode(self.tuples.row_bytes_mut(idx));

        hot.rcv_nxt = seg.seq.wrapping_add(1);
        hot.last_ack_sent = hot.rcv_nxt;
        // RFC 7323 §2.2: SYN / SYN-ACK window is NEVER scaled!
        hot.snd_wnd = seg.window as u32;
        hot.snd_wl1 = seg.seq;
        hot.snd_wl2 = seg.ack;
        meta.max_snd_wnd = hot.snd_wnd;
        meta.rcv_max_adv_edge = hot.rcv_nxt.wrapping_add(hot.rcv_wnd);

        let eff_mss = self.effective_mss(tuple, &warm, &opts);
        hot.cwnd = INITIAL_CWND_SEGS.saturating_mul(eff_mss);
        self.aux[idx].scoreboard = SackScoreboard::new(eff_mss);

        if has_ack {
            // Standard active open: SYN_SENT + SYN|ACK -> ESTABLISHED!
            hot.snd_una = seg.ack;
            hot.state = TcpState::Established as u8;
            timers.rto_deadline_us = 0;
            warm.rto_count = 0;
            if timers.last_activity_us > 0 && now_us > timers.last_activity_us {
                let rtt_us = (now_us - timers.last_activity_us).min(u32::MAX as u64) as u32;
                self.update_rtt(idx, hot, &mut warm, rtt_us);
            } else {
                hot.rto_us = self.config.min_rto_us;
            }
            if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0 {
                timers.keepalive_deadline_us =
                    now_us.saturating_add((opts.keepidle_secs as u64) * 1_000_000);
                self.arm_timer(idx, timers.keepalive_deadline_us);
            }
            self.emit_ack(idx, tuple, hot, &mut meta, &mut timers, now_us, sink);
            actions.push_wake(h.wait_token(), Readiness::OUT);
        } else {
            // Simultaneous open / self-connect: SYN_SENT + bare SYN -> SYN_RECEIVED!
            hot.state = TcpState::SynReceived as u8;
            timers.rto_deadline_us = now_us.saturating_add(DEFAULT_INITIAL_RTO_US as u64);
            self.arm_timer(idx, timers.rto_deadline_us);
            self.emit_syn(idx, tuple, hot, now_us, true, sink);
        }

        hot.encode(self.hot.row_bytes_mut(idx));
        warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        timers.encode(self.timers.row_bytes_mut(idx));
        SegmentOutcome::Handled
    }

    pub(super) fn on_segment_time_wait(
        &mut self,
        h: ConnHandle,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        seg: &ParsedTcpSegment<'_>,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> SegmentOutcome {
        let idx = h.index as usize;
        // RFC 1337 TIME_WAIT assassination protection: ignore RST in TIME_WAIT!
        if (seg.flags & TCP_RST) != 0 {
            if self.config.ignore_rst_in_timewait {
                return SegmentOutcome::Handled;
            }
            self.free_slot(h);
            return SegmentOutcome::Handled;
        }

        // RFC 1122 / Linux TIME_WAIT reuse on new SYN with higher sequence or newer timestamp!
        if (seg.flags & TCP_SYN) != 0 && (seg.flags & TCP_ACK) == 0 && self.config.timewait_reuse {
            let ts_ok = if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                seg.options
                    .timestamp
                    .map(|(tsval, _)| seq_gt(tsval, hot.ts_recent) || tsval == hot.ts_recent)
                    .unwrap_or(false)
            } else {
                false
            };
            if seq_gt(seg.seq, hot.rcv_nxt) || ts_ok {
                self.free_slot(h);
                return SegmentOutcome::TimeWaitReused;
            }
        }

        // Duplicate FIN in TIME_WAIT extends 2MSL timer and re-sends ACK!
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        if (seg.flags & TCP_FIN) != 0 {
            timers.timewait_deadline_us = now_us.saturating_add(self.config.timewait_us);
            timers.encode(self.timers.row_bytes_mut(idx));
            self.arm_timer(idx, timers.timewait_deadline_us);
        }
        self.emit_ack(idx, tuple, hot, &mut meta, &mut timers, now_us, sink);
        hot.encode(self.hot.row_bytes_mut(idx));
        SegmentOutcome::Handled
    }
}
