use super::*;

impl TcpEngine {
    // Packet Ingress (Zero Global Lock on Established Fast Path!)
    // ========================================================================

    /// Route an incoming TCP segment to its flow-hash shard, handling listener lookup,
    /// backlog enforcement, stateless SYN cookies, TIME_WAIT reuse, and stateless RST.
    #[allow(clippy::too_many_arguments)]
    pub fn on_tcp_segment(
        &self,
        seg: &ParsedTcpSegment<'_>,
        dedicated_ingress: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
        batch_mode: bool,
    ) {
        let hash = flow_hash_from_tuple(&seg.dst_ip, &seg.src_ip, seg.dst_port, seg.src_port);
        let shard_idx = self.shard_for_hash(hash);

        // Fast path: acquire ONLY this flow's shard mutex!
        let outcome = {
            let mut shard = self.lock_shard(shard_idx);
            shard.on_segment(seg, now_us, sink, actions, batch_mode)
        };

        match outcome {
            SegmentOutcome::Handled => {}
            SegmentOutcome::PassiveEstablished { listener_id, child } => {
                // Enqueue child onto listener accept queue AFTER shard lock is dropped!
                let mut ctrl = self.control.write().unwrap();
                if let Some(l) = ctrl.sockets.get_mut(&listener_id) {
                    l.syn_children.retain(|&c| c != child);
                    if l.listening && !l.shutdown_rd && (l.accept_queue.len() as u32) < l.backlog {
                        l.accept_queue.push_back(child);
                        actions.push_wake(
                            TcpSocketId::Control(listener_id).wait_token(),
                            Readiness::IN,
                        );
                    } else {
                        self.listen_drops.fetch_add(1, Ordering::Relaxed);
                        drop(ctrl);
                        self.lock_shard(child.shard as usize)
                            .abort_with_rst(child, now_us, sink, actions);
                    }
                } else {
                    drop(ctrl);
                    self.lock_shard(child.shard as usize)
                        .abort_with_rst(child, now_us, sink, actions);
                }
            }
            SegmentOutcome::NoMatchingFlow | SegmentOutcome::TimeWaitReused => {
                self.handle_unmatched_segment(
                    shard_idx,
                    hash,
                    seg,
                    dedicated_ingress,
                    now_us,
                    sink,
                    actions,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_unmatched_segment(
        &self,
        shard_idx: usize,
        hash: u64,
        seg: &ParsedTcpSegment<'_>,
        dedicated_ingress: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) {
        // Never reply to RST with RST (RFC 9293).
        if (seg.flags & TCP_RST) != 0 {
            return;
        }

        // Lookup matching listener under read lock and snapshot its parameters, then drop lock!
        let listener_snapshot = {
            let ctrl = self.control.read().unwrap();
            ctrl.match_listener(&seg.dst_ip, seg.dst_port, hash)
                .and_then(|lid| {
                    let l = ctrl.sockets.get(&lid)?;
                    Some((
                        lid,
                        l.domain,
                        l.backlog,
                        l.syn_backlog,
                        l.accept_queue.len() as u32,
                        l.syn_children.len() as u32,
                        l.to_tcp_opts_row(),
                        l.sockopts.rcvbuf,
                        l.sockopts.sndbuf,
                        l.cc_algo,
                        l.force_syn_cookies,
                    ))
                })
        };

        let Some((
            lid,
            domain,
            backlog,
            syn_backlog,
            accept_len,
            syn_len,
            l_opts,
            l_rcvbuf,
            l_sndbuf,
            l_cc,
            force_cookies,
        )) = listener_snapshot
        else {
            // No listener -> send stateless RST (RFC 9293 §3.5.2)!
            let shard = self.lock_shard(shard_idx);
            if (seg.flags & TCP_ACK) != 0 {
                shard.emit_stateless_rst(
                    &seg.dst_ip,
                    &seg.src_ip,
                    seg.dst_port,
                    seg.src_port,
                    seg.ack,
                    0,
                    false,
                    sink,
                );
            } else {
                let ack = seg.seq.wrapping_add(seg.seg_len());
                shard.emit_stateless_rst(
                    &seg.dst_ip,
                    &seg.src_ip,
                    seg.dst_port,
                    seg.src_port,
                    0,
                    ack,
                    true,
                    sink,
                );
            }
            return;
        };

        let is_bare_syn = (seg.flags & TCP_SYN) != 0 && (seg.flags & TCP_ACK) == 0;
        let is_bare_ack = (seg.flags & TCP_ACK) != 0 && (seg.flags & TCP_SYN) == 0;

        if is_bare_syn {
            // Reject non-unicast src/dst SYNs (gVisor TestListenNoAcceptNonUnicastV4/V6)!
            if seg.dst_ip.is_non_unicast() || seg.src_ip.is_non_unicast() {
                return;
            }
            self.passive_attempts.fetch_add(1, Ordering::Relaxed);

            // If accept queue is full: drop SYN! (gVisor TestListenBacklogFull)
            if accept_len >= backlog {
                self.listen_drops.fetch_add(1, Ordering::Relaxed);
                self.passive_failed_attempts.fetch_add(1, Ordering::Relaxed);
                return;
            }

            // Use stateless SYN cookies when SYN queue is full or forced!
            if force_cookies || syn_len >= syn_backlog {
                self.emit_syn_cookie_syn_ack(seg, &l_opts, l_rcvbuf, now_us, sink);
                self.syn_cookies_sent.fetch_add(1, Ordering::Relaxed);
                return;
            }

            // Normal passive open: allocate SynReceived child in target shard!
            let epoch = self.sandbox_epoch();
            let child = {
                let mut shard = self.lock_shard(shard_idx);
                self.shard_active[shard_idx].store(true, Ordering::SeqCst);
                shard.accept_passive_syn(
                    lid,
                    domain,
                    seg,
                    l_opts,
                    l_rcvbuf,
                    l_sndbuf,
                    l_cc,
                    dedicated_ingress,
                    epoch,
                    now_us,
                    sink,
                )
            };
            let mut ctrl = self.control.write().unwrap();
            if let Some(l) = ctrl.sockets.get_mut(&lid) {
                l.syn_children.push(child);
            }
            return;
        }

        if is_bare_ack {
            // Check stateless SYN cookie first!
            let tsecr = seg.options.timestamp.map(|(_, ecr)| ecr);
            if let Some(decoded) = self.syn_cookie_secret.verify(
                &seg.dst_ip,
                seg.dst_port,
                &seg.src_ip,
                seg.src_port,
                seg.seq,
                seg.ack,
                tsecr,
                now_us,
            ) {
                if accept_len >= backlog {
                    self.listen_drops.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                self.syn_cookies_accepted.fetch_add(1, Ordering::Relaxed);
                let epoch = self.sandbox_epoch();
                let child = {
                    let mut shard = self.lock_shard(shard_idx);
                    self.shard_active[shard_idx].store(true, Ordering::SeqCst);
                    shard.accept_syn_cookie_ack(
                        lid,
                        domain,
                        seg,
                        decoded.mss,
                        decoded.snd_wscale,
                        decoded.sack_permitted,
                        decoded.ts_enabled,
                        l_opts,
                        l_rcvbuf,
                        l_sndbuf,
                        l_cc,
                        dedicated_ingress,
                        epoch,
                        now_us,
                        sink,
                        actions,
                    )
                };
                let mut ctrl = self.control.write().unwrap();
                if let Some(l) = ctrl.sockets.get_mut(&lid) {
                    if l.listening && !l.shutdown_rd && (l.accept_queue.len() as u32) < l.backlog {
                        l.accept_queue.push_back(child);
                        actions.push_wake(TcpSocketId::Control(lid).wait_token(), Readiness::IN);
                    } else {
                        drop(ctrl);
                        self.lock_shard(child.shard as usize)
                            .abort_with_rst(child, now_us, sink, actions);
                    }
                } else {
                    drop(ctrl);
                    self.lock_shard(child.shard as usize)
                        .abort_with_rst(child, now_us, sink, actions);
                }
                return;
            }
            // Bare ACK hitting listener that is NOT a valid SYN cookie -> send RST (gVisor TestSendRstOnListenerRxAck)!
            self.syn_cookies_rejected.fetch_add(1, Ordering::Relaxed);
            let shard = self.lock_shard(shard_idx);
            shard.emit_stateless_rst(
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
    }

    pub(super) fn emit_syn_cookie_syn_ack(
        &self,
        seg: &ParsedTcpSegment<'_>,
        l_opts: &TcpOptsRow,
        l_rcvbuf: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        let local_mss = {
            let ip_hdr = if seg.dst_ip.version == 4 { 20 } else { 40 };
            let raw = self.config.mtu.saturating_sub(ip_hdr + 20) as u16;
            if l_opts.maxseg_override > 0 {
                raw.min(l_opts.maxseg_override)
            } else {
                raw
            }
        };
        let peer_mss = seg.options.mss.unwrap_or(536).max(88);
        let eff_peer_mss = peer_mss.min(local_mss);
        let ts_neg = self.config.enable_timestamps && seg.options.timestamp.is_some();
        let wscale_neg =
            ts_neg && self.config.enable_window_scaling && seg.options.window_scale.is_some();
        let sack_neg = ts_neg && self.config.enable_sack && seg.options.sack_permitted;

        let (cookie_isn, cookie_tsval) = self.syn_cookie_secret.generate(
            &seg.dst_ip,
            seg.dst_port,
            &seg.src_ip,
            seg.src_port,
            seg.seq,
            eff_peer_mss,
            if wscale_neg {
                seg.options.window_scale
            } else {
                None
            },
            sack_neg,
            ts_neg,
            now_us,
        );

        let opts = TcpOptions {
            mss: Some(local_mss),
            window_scale: if wscale_neg {
                Some(self.config.rcv_wscale(l_rcvbuf, l_opts.opt_flags))
            } else {
                None
            },
            sack_permitted: sack_neg,
            timestamp: if ts_neg {
                Some((cookie_tsval, seg.options.timestamp.unwrap().0))
            } else {
                None
            },
            ..Default::default()
        };
        let mut flags = TCP_SYN | TCP_ACK;
        if self.config.enable_ecn && (seg.flags & (TCP_ECE | 0x80)) == (TCP_ECE | 0x80) {
            flags |= TCP_ECE;
        }
        let total_len = tcp_packet_len(seg.dst_ip.version, &opts, 0);
        let mut nic_flags = 0u16;
        if self.config.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        if !(seg.dst_ip.is_loopback() && seg.src_ip.is_loopback()) {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        let frame_meta = NicFrameMeta::new(nic_flags, 0, total_len as u32);
        let params = TcpTxParams {
            src_ip: &seg.dst_ip,
            dst_ip: &seg.src_ip,
            src_port: seg.dst_port,
            dst_port: seg.src_port,
            seq: cookie_isn,
            ack: seg.seq.wrapping_add(1),
            flags,
            window: l_rcvbuf.min(u16::MAX as u32) as u16,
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

    // ========================================================================
    // Flush, Timers, ICMP Errors, ProcFS, Snapshots, Clone Reset, M8 Upgrades
    // ========================================================================

    pub fn flush_all_pending_tx(&self, now_us: u64, sink: &mut impl TxFrameSink) -> usize {
        let mut total = 0;
        for i in 0..self.shards.len() {
            if !self.shard_active[i].load(Ordering::Acquire) {
                continue;
            }
            let mut shard = self.lock_shard(i);
            total += shard.flush_pending_tx(now_us, sink);
            if shard.live_count() == 0 {
                self.shard_active[i].store(false, Ordering::Release);
            }
        }
        total
    }

    pub fn poll_all_timers(
        &self,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> usize {
        let mut total = 0;
        for i in 0..self.shards.len() {
            if !self.shard_active[i].load(Ordering::Acquire) {
                continue;
            }
            let mut shard = self.lock_shard(i);
            total += shard.poll_timers(now_us, sink, actions);
            if shard.live_count() == 0 {
                self.shard_active[i].store(false, Ordering::Release);
            }
        }
        total
    }

    pub fn next_timer_deadline_us(&self) -> Option<u64> {
        let mut best: Option<u64> = None;
        for i in 0..self.shards.len() {
            if !self.shard_active[i].load(Ordering::SeqCst) {
                continue;
            }
            if let Some(d) = self.lock_shard(i).next_timer_deadline_us() {
                best = Some(match best {
                    Some(prev) => prev.min(d),
                    None => d,
                });
            }
        }
        best
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_icmp_packet_too_big(
        &self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        next_hop_mtu: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> bool {
        let idx = self.shard_for_tuple(local_ip, local_port, remote_ip, remote_port);
        self.lock_shard(idx).on_icmp_packet_too_big(
            local_ip,
            local_port,
            remote_ip,
            remote_port,
            next_hop_mtu,
            now_us,
            sink,
        )
    }

    pub fn on_icmp_unreachable(
        &self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        errno: Errno,
        actions: &mut DeferredActions,
    ) -> bool {
        let idx = self.shard_for_tuple(local_ip, local_port, remote_ip, remote_port);
        self.lock_shard(idx).on_icmp_unreachable(
            local_ip,
            local_port,
            remote_ip,
            remote_port,
            errno,
            actions,
        )
    }

    pub fn collect_proc_entries(&self) -> Vec<TcpProcEntry> {
        let mut out = Vec::new();
        {
            let ctrl = self.control.read().unwrap();
            for s in ctrl.sockets.values() {
                if s.listening && !s.shutdown_rd {
                    let ip = s.bound_ip.unwrap_or(if s.domain == AF_INET as u8 {
                        IpAddrBytes::UNSPEC_V4
                    } else {
                        IpAddrBytes::UNSPEC_V6
                    });
                    out.push(TcpProcEntry {
                        handle: ConnHandle::new(0, s.id, 1),
                        inode: s.inode,
                        ip_version: ip.version,
                        local_ip: ip,
                        local_port: s.bound_port,
                        remote_ip: if ip.version == 4 {
                            IpAddrBytes::UNSPEC_V4
                        } else {
                            IpAddrBytes::UNSPEC_V6
                        },
                        remote_port: 0,
                        state: TcpState::Listen,
                        tx_queue: 0,
                        rx_queue: s.accept_queue.len() as u32,
                        retransmits: 0,
                        rto_us: 0,
                    });
                }
            }
        }
        for i in 0..self.shards.len() {
            self.lock_shard(i).collect_proc_entries(&mut out);
        }
        out
    }
}
