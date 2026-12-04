use super::*;

impl NetStack {
    /// Bound `tx_queue` at `frames` (default [`TX_QUEUE_MAX_FRAMES`]); frames past it are dropped
    /// at the tail and counted in `eth0`'s `tx_drop`.
    pub fn set_tx_queue_limit(&self, frames: usize) {
        self.tx_queue_limit.store(frames, Ordering::Relaxed);
    }

    /// Remove `eth0`'s routes, for a sandbox with no NIC behind `eth0`: off-box destinations
    /// then fail with `ENETUNREACH`, as on Linux with no route, instead of queueing frames.
    pub fn remove_eth0_routes(&self) {
        self.iface
            .write()
            .unwrap()
            .remove_routes_via(ETH0_IFINDEX, RT_TABLE_MAIN);
    }

    /// `ENETUNREACH` for a destination that is neither local nor covered by a route.
    pub(super) fn require_route(&self, dst: IpAddrBytes) -> Result<(), Errno> {
        let ip = dst.to_v4_mapped().map_or_else(|| dst.to_ip(), IpAddr::V4);
        if ip.is_loopback()
            || ip.is_unspecified()
            || self.iface.read().unwrap().lookup_route(ip).is_some()
        {
            Ok(())
        } else {
            Err(Errno::ENETUNREACH)
        }
    }

    /// UDP-specific route check: in addition to `require_route`, allows IPv4 multicast
    /// when the socket has `IP_MULTICAST_IF` configured, and allows IPv4 limited broadcast
    /// (`255.255.255.255`) when loopback is present (checked for `SO_BROADCAST` in `udp::sendto`).
    pub(super) fn require_udp_route(&self, id: UdpSocketId, dst: IpAddrBytes) -> Result<(), Errno> {
        if dst.version == 0 {
            return Ok(());
        }
        let ip = dst.to_v4_mapped().map_or_else(|| dst.to_ip(), IpAddr::V4);
        if let IpAddr::V4(v4) = ip {
            if v4 == Ipv4Addr::BROADCAST {
                return Ok(());
            }
            if v4.is_multicast() && self.udp.lock().unwrap().has_multicast_send_if(id) {
                return Ok(());
            }
        } else if let IpAddr::V6(v6) = ip
            && v6.is_multicast()
            && self.udp.lock().unwrap().has_multicast_send_if_v6(id)
        {
            return Ok(());
        }
        self.require_route(dst)
    }

    /// Returns `true` if external outbound frames are currently queued for virtual NIC TX drain.
    pub fn has_pending_tx(&self) -> bool {
        !self.tx_queue.lock().unwrap().is_empty()
    }

    // ========================================================================
    // Virtual NIC Batch RX / TX & Loopback Delivery
    // ========================================================================

    /// Ingest a batch of virtual NIC frames, running inbound NAT, IPv4 fragment reassembly,
    /// L4 demux (with GRO/ACK coalescing), and advancing `rx_consumer_idx` strictly at the
    /// batch boundary.
    pub fn process_rx_batch(
        &self,
        frames: &[(NicFrameMeta, &[u8])],
        now_us: u64,
    ) -> (usize, DeferredActions) {
        let batch_mode = frames.len() > 1;
        let (mut actions, tx_actions) = self.with_tx(now_us, |tx| {
            let mut actions = DeferredActions::new();
            for &(meta, raw) in frames {
                self.process_single_rx(meta, raw, false, now_us, tx, &mut actions, batch_mode);
            }
            // Flush any coalesced batch ACKs before finishing batch!
            if batch_mode {
                self.tcp.flush_all_pending_tx(now_us, tx);
            }
            actions
        });

        // Flush any guardrail-buffered outbound prefixes that previously hit TCP EAGAIN
        // now that peer ACKs / window updates may have freed SO_SNDBUF.
        actions.extend(self.flush_all_guardrail_pending(now_us));

        // Advance rx_consumer_idx cleanly at batch boundary.
        self.rx_consumer_idx
            .fetch_add(frames.len() as u64, Ordering::Release);

        actions.extend(tx_actions);
        (frames.len(), actions)
    }

    /// Drain all queued outbound external TX frames into `sink` without holding `tx_queue` across
    /// sink I/O (ring pushes / `eventfd` wakeups). Unsent frames on sink backpressure are prepended
    /// back to the front of `tx_queue` in FIFO order.
    ///
    /// # Concurrency
    /// Callers must serialize concurrent invocations of `drain_tx_batch` (single-drainer
    /// contract, satisfied by `WardenShmNicPump`'s `shared.tx` lock) to preserve strict FIFO
    /// frame ordering.
    pub fn drain_tx_batch(
        &self,
        sink: &mut impl TxFrameSink,
        now_us: u64,
    ) -> (usize, DeferredActions) {
        let (_, actions) = self.with_tx(now_us, |tx| self.tcp.flush_all_pending_tx(now_us, tx));

        let mut local = {
            let mut q = self.tx_queue.lock().unwrap();
            if q.is_empty() {
                return (0, actions);
            }
            core::mem::take(&mut *q)
        };

        let mut drained = 0usize;
        while let Some(frame) = local.pop_front() {
            let ok = sink.emit_in_place(frame.meta, frame.bytes.len(), |dst| {
                dst.copy_from_slice(&frame.bytes);
            });
            if !ok {
                local.push_front(frame);
                let mut q = self.tx_queue.lock().unwrap();
                while let Some(unsent) = local.pop_back() {
                    q.push_front(unsent);
                }
                break;
            }
            drained += 1;
        }
        (drained, actions)
    }

    /// Move all queued outbound external TX frames into `out` without copying payloads or
    /// holding `tx_queue` during subsequent NIC ring emission (`O(1)` swap when `out` is empty).
    pub fn drain_tx_frames(
        &self,
        out: &mut VecDeque<CapturedFrame>,
        now_us: u64,
    ) -> (usize, DeferredActions) {
        let (_, actions) = self.with_tx(now_us, |tx| self.tcp.flush_all_pending_tx(now_us, tx));
        let mut q = self.tx_queue.lock().unwrap();
        let n = q.len();
        if out.is_empty() {
            core::mem::swap(out, &mut *q);
        } else {
            out.append(&mut *q);
        }
        (n, actions)
    }

    /// Advance all TCP/reassembly timers at `now_us` and drain any pending loopback frames.
    pub fn poll_timers(&self, now_us: u64) -> DeferredActions {
        self.reasm.lock().unwrap().expire(now_us);
        let (mut actions, tx_actions) = self.with_tx(now_us, |tx| {
            let mut actions = DeferredActions::new();
            self.tcp.poll_all_timers(now_us, tx, &mut actions);
            actions
        });
        self.prune_closed_guardrail_flows();
        actions.extend(self.flush_all_guardrail_pending(now_us));
        actions.extend(tx_actions);
        if self.has_pending_loopback() {
            actions.extend(self.drain_loopback(now_us));
        }
        actions
    }

    pub fn next_timer_deadline_us(&self) -> Option<u64> {
        let tcp = self.tcp.next_timer_deadline_us();
        let reasm = self.reasm.lock().unwrap().next_expiry_us();
        match (tcp, reasm) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Reset the earliest-armed-timer watermark before scanning shards to park.
    #[inline]
    pub fn reset_timer_armed(&self) {
        self.tcp
            .timer_armed()
            .store(u64::MAX, std::sync::atomic::Ordering::SeqCst);
    }

    /// Earliest timer deadline armed since [`Self::reset_timer_armed`], or `u64::MAX` if none.
    #[inline]
    pub fn earliest_timer_armed(&self) -> u64 {
        self.tcp
            .timer_armed()
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Returns `true` if any loopback shard currently holds undrained frames.
    pub fn has_pending_loopback(&self) -> bool {
        self.lo_shards
            .iter()
            .any(|s| !s.0.queue.lock().unwrap().is_empty())
    }

    /// Total number of queued, undrained loopback frames across all loopback shards.
    pub fn pending_loopback_len(&self) -> usize {
        self.lo_shards
            .iter()
            .map(|s| s.0.queue.lock().unwrap().len())
            .sum()
    }

    /// Enqueue a frame directly onto its per-flow loopback shard without draining yet.
    ///
    /// Used by tests and handover harnesses to stage in-flight loopback frames prior to
    /// snapshotting or concurrent drain verification.
    pub fn enqueue_loopback_frame(&self, frame: CapturedFrame) {
        let lo_shard = self.loopback_shard_for_frame(&frame.bytes);
        {
            let mut st = self.stats_lo.lock().unwrap();
            st.tx_packets += 1;
            st.tx_bytes += frame.bytes.len() as u64;
        }
        self.lo_shards[lo_shard]
            .0
            .queue
            .lock()
            .unwrap()
            .push_back(frame);
    }

    /// Drain all queued loopback frames across every loopback shard at `now_us`.
    pub fn drain_loopback(&self, now_us: u64) -> DeferredActions {
        let mut actions = DeferredActions::new();
        let all_mask = if self.lo_shards.len() == 64 {
            u64::MAX
        } else {
            (1u64 << self.lo_shards.len()) - 1
        };
        self.deliver_loopback(all_mask, now_us, &mut actions);
        actions
    }

    /// Run `emit` with a sink that routes every frame as it is produced, then deliver any
    /// loopback frames it queued.
    pub(super) fn with_tx<R>(
        &self,
        now_us: u64,
        emit: impl FnOnce(&mut StackTx<'_>) -> R,
    ) -> (R, DeferredActions) {
        let mut tx = StackTx {
            stack: self,
            now_us,
            looped_shards: 0,
        };
        let r = emit(&mut tx);
        let mut actions = DeferredActions::new();
        if tx.looped_shards != 0 {
            self.deliver_loopback(tx.looped_shards, now_us, &mut actions);
        }
        (r, actions)
    }

    /// Compute the symmetric per-flow loopback shard index for a raw IPv4/IPv6 frame.
    ///
    /// Both directions of a TCP or UDP loopback flow hash to the same shard, so a single
    /// per-shard `drain_lock` serializes the entire flow without cross-shard ping-pong.
    #[inline]
    pub(super) fn loopback_shard_for_frame(&self, frame: &[u8]) -> usize {
        if self.lo_shard_mask == 0 || frame.len() < 20 {
            return 0;
        }
        match frame[0] >> 4 {
            4 => {
                let ihl = ((frame[0] & 0x0f) as usize) * 4;
                let proto = frame[9];
                let frag_off = u16::from_be_bytes([frame[6], frame[7]]) & 0x1fff;
                if (proto == IP_PROTO_TCP || proto == IP_PROTO_UDP)
                    && frag_off == 0
                    && ihl >= 20
                    && frame.len() >= ihl + 4
                {
                    let src = IpAddrBytes::v4(frame[12], frame[13], frame[14], frame[15]);
                    let dst = IpAddrBytes::v4(frame[16], frame[17], frame[18], frame[19]);
                    let sp = u16::from_be_bytes([frame[ihl], frame[ihl + 1]]);
                    let dp = u16::from_be_bytes([frame[ihl + 2], frame[ihl + 3]]);
                    (flow_hash_from_tuple(&src, &dst, sp, dp) as usize) & self.lo_shard_mask
                } else {
                    0
                }
            }
            6 if frame.len() >= 44 => {
                let next_hdr = frame[6];
                if next_hdr == IP_PROTO_TCP || next_hdr == IP_PROTO_UDP {
                    let mut src_b = [0u8; 16];
                    let mut dst_b = [0u8; 16];
                    src_b.copy_from_slice(&frame[8..24]);
                    dst_b.copy_from_slice(&frame[24..40]);
                    let src = IpAddrBytes::v6(src_b);
                    let dst = IpAddrBytes::v6(dst_b);
                    let sp = u16::from_be_bytes([frame[40], frame[41]]);
                    let dp = u16::from_be_bytes([frame[42], frame[43]]);
                    (flow_hash_from_tuple(&src, &dst, sp, dp) as usize) & self.lo_shard_mask
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    /// Route one emitted frame: loopback destinations go to their flow's `lo_shards` queue
    /// (returning `Some(lo_shard_idx)`); external frames pass through egress port-block NAT
    /// (when configured) onto `tx_queue` (returning `None`).
    pub(super) fn route_frame(&self, mut frame: CapturedFrame, now_us: u64) -> Option<usize> {
        let suppress_v6_mcast_loop = frame.meta.has_flag(NIC_FLAG_EGRESS)
            && frame.bytes.len() >= 40
            && (frame.bytes[0] >> 4) == 6
            && frame.bytes[24] == 0xff;
        if !suppress_v6_mcast_loop && self.is_frame_dst_local(&frame.bytes) {
            let lo_shard = self.loopback_shard_for_frame(&frame.bytes);
            {
                let mut st = self.stats_lo.lock().unwrap();
                st.tx_packets += 1;
                st.tx_bytes += frame.bytes.len() as u64;
            }
            self.lo_shards[lo_shard]
                .0
                .queue
                .lock()
                .unwrap()
                .push_back(frame);
            return Some(lo_shard);
        }
        // Egress port-block NAT is skipped on dedicated ingress / IPv6.
        let keep = {
            let mut nat = self.nat.lock().unwrap();
            nat.blocks().is_empty()
                || matches!(
                    nat.translate_outbound(&mut frame.bytes, &mut frame.meta, now_us),
                    NatOutcome::Translated { .. } | NatOutcome::Bypassed
                )
        };
        let mut q = self.tx_queue.lock().unwrap();
        let mut st = self.stats_eth0.lock().unwrap();
        if keep && q.len() < self.tx_queue_limit.load(Ordering::Relaxed) {
            st.tx_packets += 1;
            st.tx_bytes += frame.bytes.len() as u64;
            q.push_back(frame);
        } else {
            st.tx_drop += 1;
        }
        None
    }

    /// Deliver queued loopback frames into RX for every shard bit in `initial_mask` until
    /// empty. Holding each shard's `drain_lock` across `pop_front` + `process_single_rx`
    /// prevents two concurrent drainers from reordering frames of the same flow, while
    /// distinct flows on different shards drain in parallel.
    pub(super) fn deliver_loopback(
        &self,
        initial_mask: u64,
        now_us: u64,
        actions: &mut DeferredActions,
    ) {
        let mut pending_mask = initial_mask;
        let mut budget = 1usize << 16;
        while pending_mask != 0 && budget > 0 {
            let shard_idx = pending_mask.trailing_zeros() as usize;
            let shard_bit = 1u64 << shard_idx;
            pending_mask &= !shard_bit;
            if shard_idx >= self.lo_shards.len() {
                continue;
            }
            let lo = &self.lo_shards[shard_idx].0;
            let _drain_guard = lo.drain_lock.lock().unwrap();
            while budget > 0 {
                let next = lo.queue.lock().unwrap().pop_front();
                let Some(lo_frame) = next else {
                    break;
                };
                budget -= 1;
                let mut tx = StackTx {
                    stack: self,
                    now_us,
                    looped_shards: 0,
                };
                self.process_single_rx(
                    lo_frame.meta,
                    &lo_frame.bytes,
                    true,
                    now_us,
                    &mut tx,
                    actions,
                    false,
                );
                // Any reply hashed to `shard_idx` is drained by this same inner loop;
                // replies hashed to another shard are scheduled after releasing `drain_lock`.
                pending_mask |= tx.looped_shards & !shard_bit;
            }
        }
    }

    pub(super) fn is_frame_dst_local(&self, frame: &[u8]) -> bool {
        if frame.len() < 20 {
            return false;
        }
        let dst_ip = match frame[0] >> 4 {
            4 => IpAddr::V4(Ipv4Addr::new(frame[16], frame[17], frame[18], frame[19])),
            6 if frame.len() >= 40 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(&frame[24..40]);
                IpAddr::V6(std::net::Ipv6Addr::from(b))
            }
            _ => return false,
        };
        if dst_ip.is_loopback() {
            return true;
        }
        if let IpAddr::V4(v4) = dst_ip
            && (v4.is_multicast() || v4 == Ipv4Addr::BROADCAST)
        {
            return true;
        }
        if let IpAddr::V6(v6) = dst_ip
            && v6.is_multicast()
        {
            return true;
        }
        let tbl = self.iface.read().unwrap();
        tbl.lookup_route(dst_ip)
            .map(|r| r.table == RT_TABLE_LOCAL)
            .unwrap_or(false)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn process_single_rx(
        &self,
        meta: NicFrameMeta,
        raw: &[u8],
        from_loopback: bool,
        now_us: u64,
        tx_sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
        batch_mode: bool,
    ) {
        if from_loopback {
            let mut st = self.stats_lo.lock().unwrap();
            st.rx_packets += 1;
            st.rx_bytes += raw.len() as u64;
        } else {
            let mut st = self.stats_eth0.lock().unwrap();
            st.rx_packets += 1;
            st.rx_bytes += raw.len() as u64;
        }

        // Run inbound NAT translation if external IPv4 packet and NAT blocks exist.
        let mut owned_buf: Option<Vec<u8>> = None;
        let dedicated_ingress = meta.has_flag(NIC_FLAG_DEDICATED_INGRESS);
        if !from_loopback && !dedicated_ingress && raw.len() >= 20 && (raw[0] >> 4) == 4 {
            let has_nat_blocks = !self.nat.lock().unwrap().blocks().is_empty();
            if has_nat_blocks {
                let dst_v4 = Ipv4Addr::new(raw[16], raw[17], raw[18], raw[19]);
                let local_v4 = self.nat.lock().unwrap().local_ipv4();
                let is_ded = self
                    .nat
                    .lock()
                    .unwrap()
                    .is_dedicated_ingress_ip(IpAddr::V4(dst_v4));
                if dst_v4 != local_v4 && !dst_v4.is_loopback() && !is_ded {
                    let mut copy = raw.to_vec();
                    let outcome = self
                        .nat
                        .lock()
                        .unwrap()
                        .translate_inbound(&mut copy, &meta, now_us);
                    match outcome {
                        NatOutcome::Translated { .. } | NatOutcome::Bypassed => {
                            owned_buf = Some(copy);
                        }
                        NatOutcome::NoMapping
                        | NatOutcome::Malformed
                        | NatOutcome::NoAvailablePort => {
                            self.stats_eth0.lock().unwrap().rx_drop += 1;
                            return;
                        }
                    }
                }
            }
        }

        let frame_slice = owned_buf.as_deref().unwrap_or(raw);
        let csum_mode =
            if meta.has_flag(NIC_FLAG_RX_CSUM) || self.config.checksum == ChecksumMode::Offloaded {
                ChecksumMode::Offloaded
            } else {
                ChecksumMode::Software
            };

        let Some(ip) = parse_ip_packet(frame_slice, csum_mode) else {
            return;
        };

        // Handle IPv4 fragment reassembly!
        let reassembled;
        let (ip_pkt, full_frame) =
            if ip.version == 4 && (ip.more_fragments || ip.frag_offset_bytes > 0) {
                let mut reasm = self.reasm.lock().unwrap();
                let Some(complete) = reasm.insert(frame_slice, &ip, now_us) else {
                    if let Some(d) = reasm.next_expiry_us() {
                        let armed = self.tcp.timer_armed();
                        if d < armed.load(std::sync::atomic::Ordering::SeqCst) {
                            armed.fetch_min(d, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    return;
                };
                drop(reasm);
                reassembled = complete;
                let Some(reparsed) = parse_ip_packet(&reassembled, csum_mode) else {
                    return;
                };
                (reparsed, reassembled.as_slice())
            } else {
                (ip, frame_slice)
            };

        match ip_pkt.protocol {
            IP_PROTO_TCP => {
                let Some(seg) = parse_tcp_from_ip(&ip_pkt, csum_mode) else {
                    return;
                };
                self.tcp.on_tcp_segment(
                    &seg,
                    dedicated_ingress,
                    now_us,
                    tx_sink,
                    actions,
                    batch_mode,
                );
                if (seg.flags & TCP_RST) != 0 {
                    self.prune_closed_guardrail_flows();
                }
            }
            IP_PROTO_UDP => {
                let Some(dgram) = parse_udp_from_ip(&ip_pkt, csum_mode) else {
                    return;
                };
                let res = self
                    .udp
                    .lock()
                    .unwrap()
                    .on_udp_datagram_at(&dgram, now_us, actions);
                if res == UdpDeliverOutcome::PortUnreachable
                    && !dgram.dst_ip.is_non_unicast()
                    && !dgram.src_ip.is_non_unicast()
                {
                    // Quote up to 548 bytes for ICMPv4 (RFC 1812) and 1232 bytes for ICMPv6
                    // (RFC 4443) so `IP_RECVERR` / `IPV6_RECVERR` delivers the original payload.
                    let (icmp_type, icmp_code, max_quote) = if dgram.dst_ip.version == 4 {
                        (
                            ICMPV4_DEST_UNREACH,
                            ICMPV4_CODE_PORT_UNREACH,
                            548usize.min(full_frame.len()),
                        )
                    } else {
                        (
                            ICMPV6_DEST_UNREACH,
                            ICMPV6_CODE_PORT_UNREACH,
                            1232usize.min(full_frame.len()),
                        )
                    };
                    let quote = &full_frame[..max_quote];
                    let total = icmp_packet_len(dgram.dst_ip.version, quote.len());
                    let mut nic_flags = 0u16;
                    if self.config.checksum == ChecksumMode::Offloaded {
                        nic_flags |= NIC_FLAG_TX_CSUM;
                    }
                    if !from_loopback {
                        nic_flags |= NIC_FLAG_EGRESS;
                    }
                    let fm = NicFrameMeta::new(nic_flags, 0, total as u32);
                    let csum = self.config.checksum;
                    tx_sink.emit_in_place(fm, total, |b| {
                        write_ip_icmp_into(
                            b,
                            &dgram.dst_ip,
                            &dgram.src_ip,
                            icmp_type,
                            icmp_code,
                            [0; 4],
                            0,
                            64,
                            quote,
                            csum,
                        );
                    });
                }
            }
            IP_PROTO_ICMP | IP_PROTO_ICMPV6 => {
                let Some(pkt) = parse_icmp_from_ip(&ip_pkt, csum_mode) else {
                    return;
                };
                let (ip_tos, ip_ttl) = if ip_pkt.version == 4 && full_frame.len() >= 20 {
                    (full_frame[1], full_frame[8])
                } else if ip_pkt.version == 6 && full_frame.len() >= 40 {
                    (
                        ((full_frame[0] & 0x0f) << 4) | (full_frame[1] >> 4),
                        full_frame[7],
                    )
                } else {
                    (0, 64)
                };
                let ifindex = if pkt.dst_ip.is_loopback() {
                    LO_IFINDEX
                } else {
                    let target_ip =
                        pkt.dst_ip
                            .to_v4()
                            .map(std::net::IpAddr::V4)
                            .unwrap_or_else(|| {
                                std::net::IpAddr::V6(std::net::Ipv6Addr::from(pkt.dst_ip.bytes))
                            });
                    self.iface
                        .read()
                        .unwrap()
                        .nl_addrs(0)
                        .into_iter()
                        .find(|(_, a)| a.addr == target_ip)
                        .map_or(ETH0_IFINDEX, |(idx, _)| idx)
                };
                let action = self
                    .icmp
                    .lock()
                    .unwrap()
                    .on_icmp_packet_with_meta(&pkt, ip_tos, ip_ttl, ifindex, tx_sink, actions);
                if let IcmpIngressAction::PropagateError { kind, quoted } = action {
                    self.propagate_icmp_error(&pkt, kind, quoted, now_us, tx_sink, actions);
                }
            }
            _ => {}
        }
    }

    pub(super) fn propagate_icmp_error(
        &self,
        pkt: &ParsedIcmpPacket<'_>,
        kind: IcmpErrorKind,
        quoted: crate::wire::icmp::QuotedFlow,
        now_us: u64,
        tx_sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) {
        let errno = match kind {
            IcmpErrorKind::PortUnreachable => Errno::ECONNREFUSED,
            IcmpErrorKind::HostUnreachable => Errno::EHOSTUNREACH,
            IcmpErrorKind::NetUnreachable => Errno::ENETUNREACH,
            IcmpErrorKind::PacketTooBig { .. } => Errno::EMSGSIZE,
            IcmpErrorKind::TimeExceeded => Errno::EHOSTUNREACH,
        };

        match quoted.inner_proto {
            IP_PROTO_TCP => {
                if let IcmpErrorKind::PacketTooBig { mtu } = kind {
                    self.tcp.on_icmp_packet_too_big(
                        &quoted.inner_src_ip,
                        quoted.inner_src_port,
                        &quoted.inner_dst_ip,
                        quoted.inner_dst_port,
                        mtu,
                        now_us,
                        tx_sink,
                    );
                } else {
                    self.tcp.on_icmp_unreachable(
                        &quoted.inner_src_ip,
                        quoted.inner_src_port,
                        &quoted.inner_dst_ip,
                        quoted.inner_dst_port,
                        errno,
                        actions,
                    );
                }
            }
            IP_PROTO_UDP => {
                let new_pmtu = match kind {
                    IcmpErrorKind::PacketTooBig { mtu } => Some(mtu),
                    _ => None,
                };
                // Extract the quoted original UDP payload (after quoted IP header + 8-byte UDP hdr).
                let udp_payload_off = quoted.inner_ip_hdr_len + 8;
                let quoted_payload = if pkt.payload.len() > udp_payload_off {
                    &pkt.payload[udp_payload_off..]
                } else {
                    &[]
                };
                self.udp.lock().unwrap().on_icmp_error(
                    &quoted.inner_src_ip,
                    quoted.inner_src_port,
                    &quoted.inner_dst_ip,
                    quoted.inner_dst_port,
                    errno,
                    new_pmtu,
                    &pkt.src_ip,
                    pkt.icmp_type,
                    pkt.code,
                    quoted_payload,
                    actions,
                );
            }
            _ => {}
        }
    }

    // ========================================================================
    // T8 Snapshots, Restore, Clone Reset (Hazard B:F5.4) & M8 Schema Upgrades
    // ========================================================================
}
