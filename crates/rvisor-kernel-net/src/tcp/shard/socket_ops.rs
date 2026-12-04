use super::*;

impl TcpShard {
    // ========================================================================
    // Application Socket Operations (Send, Recv, Shutdown, Close, Readiness)
    // ========================================================================

    /// Enqueue application data into the 4 KiB CoW extent-backed TX buffer and emit
    /// segments immediately where `cwnd`, `snd_wnd`, Nagle, and `TCP_CORK` permit.
    pub fn send(
        &mut self,
        h: ConnHandle,
        data: &[u8],
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));

        if meta.last_error != 0 {
            let err = meta.last_error;
            meta.last_error = 0;
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            return Err(Errno(err));
        }
        if (hot.flags & HOT_FLAG_SHUT_WR) != 0 {
            return Err(EPIPE);
        }
        match hot.tcp_state() {
            TcpState::Established | TcpState::CloseWait => {}
            TcpState::SynSent | TcpState::SynReceived => return Err(Errno::EAGAIN),
            TcpState::Closed => return Err(EPIPE),
            _ => return Err(EPIPE),
        }

        if data.is_empty() {
            return Ok(0);
        }
        let written = self.tx_bufs[idx].write(data, &mut self.extent_pool);
        if written == 0 {
            return Err(Errno::EAGAIN);
        }
        self.mark_buf_active(idx);
        meta.tx_len = self.tx_bufs[idx].len() as u32;

        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let orig_warm = warm;
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let orig_timers = timers;
        let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let orig_opts = opts;

        if (opts.opt_flags & OPT_FLAG_CORK) != 0 && self.aux[idx].cork_since_us == 0 {
            let start = now_us.max(1);
            self.aux[idx].cork_since_us = start;
            self.arm_timer(idx, start.saturating_add(DEFAULT_CORK_TIMEOUT_US));
        }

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

        hot.encode(self.hot.row_bytes_mut(idx));
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        if warm != orig_warm {
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
        }
        if timers != orig_timers {
            timers.encode(self.timers.row_bytes_mut(idx));
        }
        if opts != orig_opts {
            opts.encode(self.opts.row_bytes_mut(idx));
        }
        Ok(written)
    }

    /// Read received bytes from the 4 KiB CoW extent-backed RX buffer, updating the
    /// advertised receive window and emitting a window update ACK if needed.
    pub fn recv(
        &mut self,
        h: ConnHandle,
        dst: &mut [u8],
        peek: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));

        // Linux: buffered unread data is readable even after reset or close until drained!
        if !self.rx_bufs[idx].is_empty() {
            let n = if peek {
                self.rx_bufs[idx].peek_at_into(0, dst)
            } else {
                self.rx_bufs[idx].read(dst, &mut self.extent_pool)
            };
            if !peek && n > 0 {
                meta.rx_len = self.rx_bufs[idx].len() as u32;
                let prev_wnd = hot.rcv_wnd;

                // Receive buffer auto-tuning (Linux tcp_rcv_space_adjust).
                let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
                if self.config.enable_rcv_autotuning && (opts.opt_flags & OPT_FLAG_RCVBUF_LOCK) == 0
                {
                    let rtt = hot.srtt_us.max(10_000);
                    opts.rcv_auto_bytes = opts.rcv_auto_bytes.saturating_add(n as u32);
                    let now32 = now_us as u32;
                    if opts.rcv_auto_start_us == 0 {
                        opts.rcv_auto_start_us = now32;
                    } else if now32.wrapping_sub(opts.rcv_auto_start_us) >= rtt {
                        let copied = opts.rcv_auto_bytes;
                        let target = copied
                            .saturating_mul(2)
                            .clamp(self.config.default_rcvbuf, self.config.max_rcvbuf);
                        if target > meta.rx_cap {
                            meta.rx_cap = target;
                            meta.rcv_auto_target = target;
                            self.rx_bufs[idx].set_capacity(target as usize);
                        }
                        opts.rcv_auto_bytes = 0;
                        opts.rcv_auto_start_us = now32;
                    }
                    opts.encode(self.opts.row_bytes_mut(idx));
                }

                self.recompute_rcv_wnd(idx, &mut hot, &mut meta);
                let eff_mss = self.effective_mss(
                    &tuple,
                    &SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx)),
                    &TcpOptsRow::decode(self.opts.row_bytes(idx)),
                );

                // Emit window update ACK when reopening from zero/small window or >= 50% capacity!
                // Growth is measured on the window as advertised (scaled, clamped to the field), so
                // a clamped window never repeats an identical ACK that the peer counts as a dupack.
                let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                    tuple.rcv_wscale
                } else {
                    0
                };
                let adv = |w: u32| (w >> shift).min(u16::MAX as u32) << shift;
                let wnd_growth = adv(hot.rcv_wnd).saturating_sub(adv(prev_wnd));
                if matches!(
                    hot.tcp_state(),
                    TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2
                ) && wnd_growth > 0
                    && ((prev_wnd < eff_mss && hot.rcv_wnd >= eff_mss)
                        || wnd_growth >= (meta.rx_cap / 2).max(eff_mss.saturating_mul(2)))
                {
                    let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
                    self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                    timers.encode(self.timers.row_bytes_mut(idx));
                }

                hot.encode(self.hot.row_bytes_mut(idx));
                meta.encode(self.buf_meta.row_bytes_mut(idx));
            }
            return Ok(n);
        }

        if meta.last_error != 0 {
            let err = meta.last_error;
            meta.last_error = 0;
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            return Err(Errno(err));
        }

        if (hot.flags & HOT_FLAG_SHUT_RD) != 0 {
            return Ok(0);
        }

        match hot.tcp_state() {
            TcpState::CloseWait
            | TcpState::Closing
            | TcpState::LastAck
            | TcpState::TimeWait
            | TcpState::Closed => Ok(0),
            TcpState::Established
            | TcpState::FinWait1
            | TcpState::FinWait2
            | TcpState::SynSent
            | TcpState::SynReceived => Err(Errno::EAGAIN),
            TcpState::Listen => Err(Errno::ENOTCONN),
        }
    }

    /// Half-close read and/or write directions (`SHUT_RD`, `SHUT_WR`, `SHUT_RDWR`).
    pub fn shutdown(
        &mut self,
        h: ConnHandle,
        shut_rd: bool,
        shut_wr: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> Result<(), Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));

        let state = hot.tcp_state();
        if state == TcpState::Closed {
            return Err(Errno::ENOTCONN);
        }

        let mut wake = Readiness::EMPTY;
        if state == TcpState::SynSent && (shut_rd || shut_wr) {
            if shut_rd {
                hot.flags |= HOT_FLAG_SHUT_RD;
            }
            if shut_wr {
                hot.flags |= HOT_FLAG_SHUT_WR | HOT_FLAG_FIN_QUEUED;
            }
            hot.state = TcpState::Closed as u8;
            if meta.last_error == 0 {
                meta.last_error = Errno::ECONNRESET.0;
            }
            timers = TimersRow::default();
            self.remove_from_flow_map(&tuple, h);
            wake |=
                Readiness::HUP | Readiness::ERR | Readiness::IN | Readiness::OUT | Readiness::RDHUP;
            hot.encode(self.hot.row_bytes_mut(idx));
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            timers.encode(self.timers.row_bytes_mut(idx));
            opts.encode(self.opts.row_bytes_mut(idx));
            actions.push_wake(h.wait_token(), wake);
            return Ok(());
        }
        if shut_rd {
            hot.flags |= HOT_FLAG_SHUT_RD;
            wake |= Readiness::IN | Readiness::RDHUP;
        }
        if shut_wr && (hot.flags & HOT_FLAG_SHUT_WR) == 0 {
            hot.flags |= HOT_FLAG_SHUT_WR | HOT_FLAG_FIN_QUEUED;
            wake |= Readiness::OUT;
            match state {
                TcpState::Established | TcpState::SynReceived => {
                    // Emit pending TX data + FIN as cwnd/snd_wnd permit!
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
                }
                TcpState::CloseWait => {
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
                }
                _ => {}
            }
        }

        hot.encode(self.hot.row_bytes_mut(idx));
        warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        timers.encode(self.timers.row_bytes_mut(idx));
        opts.encode(self.opts.row_bytes_mut(idx));
        if !wake.is_empty() {
            actions.push_wake(h.wait_token(), wake);
        }
        Ok(())
    }

    /// Close a TCP connection (honoring `SO_LINGER` and Linux RST-on-unread-data semantics).
    pub fn close(
        &mut self,
        h: ConnHandle,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> Result<(), Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let state = hot.tcp_state();

        let linger_zero = (opts.opt_flags & OPT_FLAG_LINGER_ON) != 0 && opts.linger_secs == 0;
        let has_unread = !self.rx_bufs[idx].is_empty();

        // Linux & gVisor semantics:
        // - SO_LINGER(on, 0) sends RST immediately and aborts.
        // - Closing an active socket with unread RX data sends RST (TestRstOnCloseWithUnreadData).
        if (linger_zero || has_unread)
            && matches!(
                state,
                TcpState::SynReceived
                    | TcpState::Established
                    | TcpState::FinWait1
                    | TcpState::FinWait2
                    | TcpState::CloseWait
            )
        {
            self.emit_stateless_rst(
                &tuple.local_addr(),
                &tuple.remote_addr(),
                tuple.local_port,
                tuple.remote_port,
                hot.snd_nxt,
                hot.rcv_nxt,
                true,
                sink,
            );
            self.free_slot(h);
            actions.push_wake(h.wait_token(), Readiness::HUP);
            return Ok(());
        }

        if state == TcpState::Closed || state == TcpState::SynSent {
            self.free_slot(h);
            return Ok(());
        }

        hot.flags |= HOT_FLAG_USER_CLOSED;
        hot.encode(self.hot.row_bytes_mut(idx));
        self.shutdown(h, true, true, now_us, sink, actions)?;
        // An orphaned socket already in `FIN_WAIT2` (e.g. after `shutdown(SHUT_WR)` followed by
        // `close()`) arms the `tcp_fin_timeout` orphan timer so its slot and port cannot leak
        // forever if the peer never sends FIN or RST.
        if state == TcpState::FinWait2 && self.is_handle_live(h) {
            let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
            if timers.timewait_deadline_us == 0 {
                timers.timewait_deadline_us = now_us.saturating_add(self.config.timewait_us);
                timers.encode(self.timers.row_bytes_mut(idx));
                self.arm_timer(idx, timers.timewait_deadline_us);
            }
        }
        Ok(())
    }

    /// Immediately abort a connection (e.g. a `SYN_RCVD` child on listener shutdown) by sending
    /// RST and freeing the slot.
    pub fn abort_with_rst(
        &mut self,
        h: ConnHandle,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return;
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        if matches!(
            hot.tcp_state(),
            TcpState::SynReceived
                | TcpState::Established
                | TcpState::FinWait1
                | TcpState::FinWait2
                | TcpState::CloseWait
        ) {
            self.emit_stateless_rst(
                &tuple.local_addr(),
                &tuple.remote_addr(),
                tuple.local_port,
                tuple.remote_port,
                hot.snd_nxt,
                hot.rcv_nxt,
                true,
                sink,
            );
        }
        self.free_slot(h);
        actions.push_wake(h.wait_token(), Readiness::HUP);
    }

    /// Compute Linux `POLL*` readiness bitmask for `poll` / `epoll` without side effects.
    pub fn poll_readiness(&self, h: ConnHandle) -> Readiness {
        if !self.is_handle_live(h) {
            return Readiness::NVAL;
        }
        let idx = h.index as usize;
        let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut mask = Readiness::EMPTY;

        if meta.last_error != 0 {
            mask |= Readiness::ERR | Readiness::IN | Readiness::OUT;
        }

        match hot.tcp_state() {
            TcpState::Closed => {
                mask |= Readiness::IN | Readiness::OUT | Readiness::RDHUP | Readiness::HUP;
            }
            TcpState::SynSent | TcpState::SynReceived => {}
            TcpState::Established => {
                if !self.rx_bufs[idx].is_empty() || (hot.flags & HOT_FLAG_SHUT_RD) != 0 {
                    mask |= Readiness::IN;
                }
                if self.tx_bufs[idx].available() > 0 && (hot.flags & HOT_FLAG_SHUT_WR) == 0 {
                    mask |= Readiness::OUT;
                }
            }
            TcpState::FinWait1 | TcpState::FinWait2 => {
                if !self.rx_bufs[idx].is_empty() || (hot.flags & HOT_FLAG_SHUT_RD) != 0 {
                    mask |= Readiness::IN;
                }
            }
            TcpState::CloseWait => {
                mask |= Readiness::IN | Readiness::RDHUP;
                if self.tx_bufs[idx].available() > 0 && (hot.flags & HOT_FLAG_SHUT_WR) == 0 {
                    mask |= Readiness::OUT;
                }
            }
            TcpState::Closing | TcpState::LastAck | TcpState::TimeWait => {
                mask |= Readiness::IN | Readiness::RDHUP | Readiness::HUP;
            }
            TcpState::Listen => {}
        }

        mask
    }

    /// Populate Linux `struct tcp_info` (104 B) from columnar rows.
    pub fn tcp_info(&self, h: ConnHandle, now_us: u64) -> Option<TcpInfo> {
        if !self.is_handle_live(h) {
            return None;
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let eff_mss = self.effective_mss(&tuple, &warm, &opts);

        let mut tcpi_options = 0u8;
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            tcpi_options |= 1;
        }
        if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
            tcpi_options |= 2;
        }
        if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tcpi_options |= 4;
        }
        if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 {
            tcpi_options |= 8;
        }

        let (rtt_us, rttvar_us, rto_us) = if self.v3_activated
            && let Some(v3) = &self.rtt_ns_v3
        {
            let r3 = RttNsV3Row::decode(v3.row_bytes(idx));
            (
                (r3.srtt_ns / 1000) as u32,
                (r3.rttvar_ns / 1000) as u32,
                (r3.rto_ns / 1000) as u32,
            )
        } else {
            (hot.srtt_us, hot.rttvar_us, hot.rto_us)
        };

        let unacked_bytes = hot.snd_nxt.wrapping_sub(hot.snd_una);
        let aux = &self.aux[idx];
        Some(TcpInfo {
            tcpi_state: hot.tcp_state().to_linux_state(),
            tcpi_ca_state: hot.ca_state,
            tcpi_retransmits: warm.rto_count,
            tcpi_probes: opts
                .persist_probes_sent
                .saturating_add(opts.keepalive_probes_sent),
            tcpi_backoff: warm.rto_count,
            tcpi_options,
            tcpi_wscale: (tuple.snd_wscale & 0x0f) | ((tuple.rcv_wscale & 0x0f) << 4),
            tcpi_delivery_rate_app_limited: u8::from((hot.flags & HOT_FLAG_APP_LIMITED) != 0),
            tcpi_rto: rto_us,
            tcpi_ato: DEFAULT_DELACK_US as u32,
            tcpi_snd_mss: eff_mss,
            tcpi_rcv_mss: tuple.local_mss as u32,
            tcpi_unacked: unacked_bytes.div_ceil(eff_mss.max(1)),
            tcpi_sacked: aux.scoreboard.sacked_bytes().div_ceil(eff_mss.max(1)),
            tcpi_lost: 0,
            tcpi_retrans: aux.retransmits_total,
            tcpi_fackets: 0,
            tcpi_last_data_sent: (now_us.saturating_sub(aux.last_data_sent_us) / 1000) as u32,
            tcpi_last_ack_sent: (now_us.saturating_sub(aux.last_ack_sent_us) / 1000) as u32,
            tcpi_last_data_recv: (now_us.saturating_sub(aux.last_data_recv_us) / 1000) as u32,
            tcpi_last_ack_recv: (now_us.saturating_sub(aux.last_ack_recv_us) / 1000) as u32,
            tcpi_pmtu: warm.pmtu,
            tcpi_rcv_ssthresh: hot.rcv_wnd,
            tcpi_rtt: rtt_us,
            tcpi_rttvar: rttvar_us,
            tcpi_snd_ssthresh: hot.ssthresh / eff_mss.max(1),
            tcpi_snd_cwnd: hot.cwnd / eff_mss.max(1),
            tcpi_advmss: tuple.local_mss as u32,
            tcpi_reordering: 3,
            tcpi_rcv_rtt: rtt_us,
            tcpi_rcv_space: self.rx_bufs[idx].capacity() as u32,
            tcpi_total_retrans: aux.retransmits_total,
        })
    }

    // ========================================================================
    // Accessors, Options & Diagnostics
    // ========================================================================

    pub fn state(&self, h: ConnHandle) -> Option<TcpState> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(TcpHotRow::decode(self.hot.row_bytes(h.index as usize)).tcp_state())
    }

    /// Number of unread bytes currently buffered in this connection's receive queue (`FIONREAD`).
    pub fn unread_bytes(&self, h: ConnHandle) -> Option<usize> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(self.rx_bufs[h.index as usize].len())
    }

    pub fn tuple(&self, h: ConnHandle) -> Option<ConnTupleRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(ConnTupleRow::decode(
            self.tuples.row_bytes(h.index as usize),
        ))
    }

    pub fn hot_row(&self, h: ConnHandle) -> Option<TcpHotRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(TcpHotRow::decode(self.hot.row_bytes(h.index as usize)))
    }

    pub fn warm_row(&self, h: ConnHandle) -> Option<SackCubicRackRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(SackCubicRackRow::decode(
            self.sack_cubic_rack.row_bytes(h.index as usize),
        ))
    }

    pub fn opts_row(&self, h: ConnHandle) -> Option<TcpOptsRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(TcpOptsRow::decode(self.opts.row_bytes(h.index as usize)))
    }

    pub fn buf_meta_row(&self, h: ConnHandle) -> Option<BufMetaRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(BufMetaRow::decode(
            self.buf_meta.row_bytes(h.index as usize),
        ))
    }

    pub fn set_opts_row(
        &mut self,
        h: ConnHandle,
        opts: TcpOptsRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let prev = TcpOptsRow::decode(self.opts.row_bytes(idx));
        opts.encode(self.opts.row_bytes_mut(idx));

        // Arm/disarm keepalive timer if toggled on an active connection.
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0
            && matches!(hot.tcp_state(), TcpState::Established | TcpState::CloseWait)
        {
            timers.keepalive_deadline_us =
                now_us.saturating_add((opts.keepidle_secs as u64).max(1) * 1_000_000);
            timers.encode(self.timers.row_bytes_mut(idx));
            self.arm_timer(idx, timers.keepalive_deadline_us);
        } else if (opts.opt_flags & OPT_FLAG_KEEPALIVE) == 0 && timers.keepalive_deadline_us != 0 {
            timers.keepalive_deadline_us = 0;
            timers.encode(self.timers.row_bytes_mut(idx));
        }
        if opts.user_timeout_ms != prev.user_timeout_ms {
            self.arm_timer(idx, user_timeout_deadline_us(&timers, &opts));
        }

        // Flush immediately if TCP_CORK was cleared or TCP_NODELAY enabled!
        let uncorked =
            (prev.opt_flags & OPT_FLAG_CORK) != 0 && (opts.opt_flags & OPT_FLAG_CORK) == 0;
        let nodelay_on =
            (prev.opt_flags & OPT_FLAG_NODELAY) == 0 && (opts.opt_flags & OPT_FLAG_NODELAY) != 0;
        if uncorked || nodelay_on {
            self.aux[idx].cork_since_us = 0;
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
            let mut opts_mut = opts;
            self.emit_pending_for_conn(
                idx,
                &tuple,
                &mut hot,
                &mut warm,
                &mut meta,
                &mut timers,
                &mut opts_mut,
                now_us,
                sink,
            );
            hot.encode(self.hot.row_bytes_mut(idx));
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            timers.encode(self.timers.row_bytes_mut(idx));
        }

        Ok(())
    }

    pub fn set_congestion_algo(
        &mut self,
        h: ConnHandle,
        algo: CongestionAlgo,
    ) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        tuple.cc_algo = algo as u8;
        tuple.encode(self.tuples.row_bytes_mut(idx));
        Ok(())
    }

    pub fn set_ttl(&mut self, h: ConnHandle, ttl: u8) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        tuple.ttl = ttl;
        tuple.encode(self.tuples.row_bytes_mut(idx));
        Ok(())
    }

    pub fn set_sndbuf(&mut self, h: ConnHandle, size: u32) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        self.tx_bufs[idx].set_capacity(size as usize);
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        meta.tx_cap = size;
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        Ok(())
    }

    pub fn set_rcvbuf(
        &mut self,
        h: ConnHandle,
        size: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        self.rx_bufs[idx].set_capacity(size as usize);
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        meta.rx_cap = size;
        meta.rcv_auto_target = size;
        let prev_wnd = hot.rcv_wnd;
        self.recompute_rcv_wnd(idx, &mut hot, &mut meta);
        if hot.rcv_wnd > prev_wnd
            && matches!(
                hot.tcp_state(),
                TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2
            )
        {
            let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
            self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
            timers.encode(self.timers.row_bytes_mut(idx));
        }
        hot.encode(self.hot.row_bytes_mut(idx));
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        Ok(())
    }

    pub fn take_last_error(&mut self, h: ConnHandle) -> i32 {
        if !self.is_handle_live(h) {
            return 0;
        }
        let idx = h.index as usize;
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let err = meta.last_error;
        if err != 0 {
            meta.last_error = 0;
            meta.encode(self.buf_meta.row_bytes_mut(idx));
        }
        err
    }

    pub fn mark_accepted(&mut self, h: ConnHandle) {
        if !self.is_handle_live(h) {
            return;
        }
        let idx = h.index as usize;
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        tuple.flags |= TUPLE_FLAG_ACCEPTED;
        tuple.encode(self.tuples.row_bytes_mut(idx));
    }

    pub fn count_syn_received_for_listener(&self, listener_id: u32) -> usize {
        let mut count = 0usize;
        for idx in 0..(self.next_slot as usize) {
            if (self.read_generation(idx) & 1) == 0 {
                continue;
            }
            let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            if hot.tcp_state() == TcpState::SynReceived {
                let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
                if tuple.listener_id == listener_id {
                    count += 1;
                }
            }
        }
        count
    }

    /// Record the VFS socket inode (`FileDescription` handle) for `/proc/net/tcp{,6}`.
    pub fn set_inode(&mut self, h: ConnHandle, inode: u64) {
        if self.is_handle_live(h) {
            self.aux[h.index as usize].inode = inode;
        }
    }

    /// Collect `/proc/net/tcp` & `/proc/net/tcp6` rows for all live connections in this shard.
    pub fn collect_proc_entries(&self, out: &mut Vec<TcpProcEntry>) {
        for idx in 0..(self.next_slot as usize) {
            let slot_gen = self.read_generation(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let state = hot.tcp_state();
            if state == TcpState::Closed {
                continue;
            }
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            out.push(TcpProcEntry {
                handle: ConnHandle::new(self.shard_id, idx as u32, slot_gen),
                inode: self.aux[idx].inode,
                ip_version: tuple.ip_version,
                local_ip: tuple.local_addr(),
                local_port: tuple.local_port,
                remote_ip: tuple.remote_addr(),
                remote_port: tuple.remote_port,
                state,
                tx_queue: self.tx_bufs[idx].len() as u32,
                rx_queue: self.rx_bufs[idx].len() as u32,
                retransmits: warm.rto_count,
                rto_us: hot.rto_us,
            });
        }
    }

    pub fn allocated_bytes(&self) -> usize {
        let mut total = self.headers.allocated_bytes()
            + self.tuples.allocated_bytes()
            + self.hot.allocated_bytes()
            + self.sack_cubic_rack.allocated_bytes()
            + self.buf_meta.allocated_bytes()
            + self.timers.allocated_bytes()
            + self.opts.allocated_bytes()
            + self.stats.allocated_bytes()
            + self.flow_map.allocated_bytes();
        if let Some(v2) = &self.ecn_v2 {
            total += v2.allocated_bytes();
        }
        if let Some(v3) = &self.rtt_ns_v3 {
            total += v3.allocated_bytes();
        }
        for b in &self.rx_bufs {
            total += b.resident_bytes();
        }
        for b in &self.tx_bufs {
            total += b.resident_bytes();
        }
        total
    }
}
