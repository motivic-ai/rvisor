use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};

use crate::address::parse_ip_packet;
use crate::nic::{NicFrame, NicFrameFlags, VirtNicFrameHeader};
use crate::tunnel::{
    MovedPayload, TUNNEL_PROTOCOL_VERSION, TunnelFlags, TunnelHeader, TunnelMessageType,
    decode_tunnel_datagram, encode_tunnel_datagram, peek_aead_replay_info,
};

use super::state::{EdgeSender, SwitchState, TunnelTxRun};
use super::{Switch, SwitchError};

impl Switch {
    // ------------------------------------------------------------------------
    // Tunnel RX Path (Peer Switch / Edge -> Switch)
    // ------------------------------------------------------------------------

    /// Poll the inbound UDP tunnel socket, authenticate/decrypt packets, enforce
    /// destination cross-tenant & epoch & lease checks, handle `Moved` control
    /// frames, buffer move-in traffic, forward stragglers, and coalesce TCP RX via GRO.
    ///
    /// For mesh traffic, tenant and environment equality are checked at the source;
    /// the tunnel header carries no environment field and the destination re-validates
    /// membership against its own mesh set only.
    ///
    /// # Concurrency
    ///
    /// Part of the single-caller dataplane contract shared with [`Self::run`], [`Self::poll_once`],
    /// and [`Self::poll_sandbox_tx`]: call from only one thread at a time and never concurrently
    /// with [`Self::run`]. Per-destination FIFO ordering of held frames and the settle-before-hold
    /// hand-off of settled IDs rely on a single dataplane caller.
    pub fn poll_tunnel_rx(&self) -> usize {
        self.drain_tunnel_rx().0
    }

    /// [`Self::poll_tunnel_rx`], also returning whether the socket reported it would block.
    pub(super) fn drain_tunnel_rx(&self) -> (usize, bool) {
        let now = self.clock.now_ms();
        let mut buf = self.tunnel_rx_buf.lock().unwrap();
        let mut received = 0usize;
        let mut gro_touched: Vec<JobId> = Vec::new();
        let mut drained = false;

        for _ in 0..self.config.rx_batch_size {
            let (len, peer_addr) = match self.transport.try_recv_from(&mut buf) {
                Ok(Some(got)) => got,
                Ok(None) => {
                    drained = true;
                    break;
                }
                Err(_) => {
                    self.state.lock().unwrap().stats.tunnel_recv_errors += 1;
                    break;
                }
            };
            received += 1;
            self.process_tunnel_datagram(&buf[..len], peer_addr, now, &mut gro_touched);
        }

        // Flush GRO buckets at end of RX batch so coalescing adds zero idle latency!
        if !gro_touched.is_empty() {
            let mut st = self.state.lock().unwrap();
            for id in gro_touched {
                let mut flushed = Vec::new();
                let delivered_nic = if let Some(sb) = st.sandboxes.get_mut(&id) {
                    sb.gro.flush_all(&mut flushed);
                    if flushed.is_empty() {
                        None
                    } else if now >= sb.lease_deadline_ms {
                        st.stats.lease_fenced_drops += flushed.len() as u64;
                        None
                    } else {
                        Some(Arc::clone(&sb.nic))
                    }
                } else {
                    None
                };

                if let Some(nic) = delivered_nic {
                    let count = nic.rx_enqueue_batch(&flushed);
                    st.stats.gro_frames_delivered += count as u64;
                }
            }
        }
        self.flush_tunnel_tx();

        (received, drained)
    }

    pub(super) fn edge_sender(
        &self,
        st: &mut SwitchState,
        header: &TunnelHeader,
        peer_addr: SocketAddr,
    ) -> Option<EdgeSender> {
        if self.config.authenticated_edges.contains(&peer_addr) {
            return Some(EdgeSender::ListedEdge);
        }
        let live_source = |grant: Option<(SocketAddr, u64)>| {
            grant.is_some_and(|(source, until)| source == peer_addr && self.clock.now_ms() < until)
        };
        let authorized = if let Some(sb) = st.sandboxes.get(&header.job_id) {
            live_source(sb.migration_source)
        } else if let Some(pending) = st.pending_move_in.get(&header.job_id) {
            pending.authorized_source == Some(peer_addr)
        } else {
            st.moving_out
                .get(&header.job_id)
                .is_some_and(|moving| live_source(moving.migration_source))
        };
        if authorized {
            return Some(EdgeSender::MigrationSource);
        }
        if header.flags.contains(TunnelFlags::EDGE_INGRESS) {
            st.stats.edge_ingress_unauthenticated_drops += 1;
        } else if header.flags.contains(TunnelFlags::CONTROL_ENDPOINT) {
            st.stats.unauthenticated_control_drops += 1;
        } else if header.flags.contains(TunnelFlags::DEDICATED_INGRESS) {
            st.stats.unauthenticated_dedicated_ingress_drops += 1;
        } else {
            st.stats.unauthenticated_egress_return_drops += 1;
        }
        None
    }

    /// Decode and deliver one inbound tunnel datagram.
    ///
    /// For mesh traffic, tenant and environment equality are checked at the source;
    /// the tunnel header carries no environment field and the destination re-validates
    /// membership against its own mesh set only.
    pub(super) fn process_tunnel_datagram(
        &self,
        datagram: &[u8],
        peer_addr: SocketAddr,
        now: u64,
        gro_touched: &mut Vec<JobId>,
    ) {
        let replay_info = peek_aead_replay_info(datagram);
        if let Some((replay_key, seq)) = replay_info
            && !self
                .state
                .lock()
                .unwrap()
                .replay_table
                .check(replay_key, seq)
        {
            self.state.lock().unwrap().stats.crypto_auth_drops += 1;
            return;
        }

        let (header, payload) = match decode_tunnel_datagram(
            datagram,
            self.config.region_id,
            &self.config.tunnel_crypto,
        ) {
            Ok(decoded) => decoded,
            Err(_) => {
                self.state.lock().unwrap().stats.crypto_auth_drops += 1;
                return;
            }
        };

        {
            let mut st = self.state.lock().unwrap();
            if let Some((replay_key, seq)) = replay_info
                && !st.replay_table.accept(replay_key, seq)
            {
                st.stats.crypto_auth_drops += 1;
                return;
            }
            st.stats.tunnel_rx_datagrams += 1;
        }

        // 1. Control frames (`Moved` & `UnknownSandbox`) updating peer location cache.
        match header.msg_type {
            TunnelMessageType::Moved => {
                if let Ok(moved) = MovedPayload::decode(&payload) {
                    let mut st = self.state.lock().unwrap();
                    st.stats.moved_control_received += 1;
                    st.location_cache.apply_moved(
                        header.job_id,
                        moved.new_worker_id,
                        moved.new_worker_addr,
                        moved.new_region_id,
                        moved.new_epoch,
                        now,
                    );
                }
                return;
            }
            TunnelMessageType::UnknownSandbox => {
                let mut st = self.state.lock().unwrap();
                if let Some(cached) = st.location_cache.get(header.job_id, now)
                    && header.epoch >= cached.epoch
                {
                    st.location_cache.remove(header.job_id);
                }
                return;
            }
            TunnelMessageType::Data | TunnelMessageType::HairpinEncap => {}
        }

        let dst_id = header.job_id;
        let is_control = header.flags.contains(TunnelFlags::CONTROL_ENDPOINT);
        let is_dedicated_ingress = header.flags.contains(TunnelFlags::DEDICATED_INGRESS);
        let is_egress_return = header.flags.contains(TunnelFlags::EGRESS_RETURN);
        let is_edge_ingress = header.flags.contains(TunnelFlags::EDGE_INGRESS);

        let edge_only = is_edge_ingress || is_control || is_dedicated_ingress || is_egress_return;

        // Determine action under switch lock.
        enum RxAction {
            Handled,
            ForwardStraggler {
                target_addr: SocketAddr,
                target_worker_id: WorkerId,
                target_region_id: u16,
                new_epoch: PlacementEpoch,
                data_network_id: u64,
                home_network_id: u64,
                payload: Vec<u8>,
            },
            NotifyMovedOnly {
                target_addr: SocketAddr,
                target_worker_id: WorkerId,
                target_region_id: u16,
                new_epoch: PlacementEpoch,
                home_network_id: u64,
            },
        }

        let action = {
            let mut st = self.state.lock().unwrap();

            let sender = if edge_only {
                let Some(sender) = self.edge_sender(&mut st, &header, peer_addr) else {
                    return;
                };
                Some(sender)
            } else {
                None
            };

            let direct_edge_src = if is_edge_ingress {
                if is_control
                    || is_dedicated_ingress
                    || is_egress_return
                    || header.flags.contains(TunnelFlags::HAIRPIN_RETURN)
                    || header.flags.contains(TunnelFlags::ENCRYPTED)
                    || header.msg_type != TunnelMessageType::Data
                    || header.src_region_id != self.config.region_id
                    || header.dst_region_id != self.config.region_id
                {
                    st.stats.edge_ingress_invalid_drops += 1;
                    return;
                }
                let expected_dst = self.config.address_config.sandbox_ipv6(dst_id);
                match parse_ip_packet(&payload).map(|p| (p.src_ip, p.dst_ip)) {
                    Some((IpAddr::V6(src_v6), IpAddr::V6(dst_v6)))
                        if dst_v6 == expected_dst
                            && self.config.address_config.is_edge_ingress_ipv6(src_v6) =>
                    {
                        (sender == Some(EdgeSender::ListedEdge)).then_some(src_v6)
                    }
                    _ => {
                        st.stats.edge_ingress_invalid_drops += 1;
                        return;
                    }
                }
            } else {
                None
            };

            // Drop an edge source with none of the four edge-only flags before delivery or buffering.
            // Inspect the fixed IPv6 header without parsing the transport header for GRO.
            let unflagged_edge_source = || {
                !edge_only
                    && payload.first_chunk::<40>().is_some_and(|ip| {
                        ip[0] >> 4 == 6
                            && ip[8..14] == self.config.address_config.edge_ingress_prefix
                    })
            };

            // Case A: Local registered destination sandbox.
            if let Some(sb) = st.sandboxes.get_mut(&dst_id) {
                if unflagged_edge_source() {
                    st.stats.unflagged_edge_ingress_source_drops += 1;
                    RxAction::Handled
                } else if header.epoch < sb.epoch {
                    st.stats.stale_epoch_drops += 1;
                    RxAction::Handled
                } else if !edge_only
                    && header.network_id != sb.network_id
                    && !sb.mesh_ids.contains(header.network_id)
                {
                    // Destination switch ALWAYS re-validates network_id (or mesh membership).
                    // The tunnel header has no tenant or environment field and gains none:
                    // tenant and environment equality are enforced at the source switch, and
                    // the destination re-validates the carried mesh_id against its own mesh set.
                    st.stats.cross_tenant_drops += 1;
                    RxAction::Handled
                } else if now >= sb.lease_deadline_ms {
                    // Inline monotonic lease fence!
                    st.stats.lease_fenced_drops += 1;
                    RxAction::Handled
                } else if !sb.rx_limiter.allow(payload.len() as u64, 1, now) {
                    st.stats.rate_limited_drops += 1;
                    RxAction::Handled
                } else if is_control {
                    // Control-plane probes over CONTROL_ENDPOINT must not reset user idle timers.
                    let _ = sb.nic.rx_enqueue(NicFrame::new_control(payload));
                    st.stats.control_endpoint_delivered += 1;
                    RxAction::Handled
                } else {
                    sb.activity.record_rx(now, 1);
                    let extra_flags = if is_dedicated_ingress {
                        NicFrameFlags::DEDICATED_INGRESS
                    } else {
                        NicFrameFlags::NORMAL
                    };
                    let mut ready = Vec::new();
                    sb.gro.push(payload, extra_flags, &mut ready);
                    let delivered = if !ready.is_empty() {
                        sb.nic.rx_enqueue_batch(&ready)
                    } else {
                        0
                    };
                    let has_pending_gro = sb.gro.pending_flows() > 0;
                    st.stats.gro_frames_delivered += delivered as u64;
                    if is_edge_ingress {
                        st.stats.edge_ingress_delivered += 1;
                    }
                    if let Some(edge_src) = direct_edge_src {
                        st.edge_ingress_peers.record(edge_src, peer_addr);
                    }
                    if has_pending_gro && !gro_touched.contains(&dst_id) {
                        gro_touched.push(dst_id);
                    }
                    RxAction::Handled
                }
            }
            // Case B: Target switch buffering frames during L4 move-in before attach.
            // Destination re-validates mesh membership only; the tunnel header carries no
            // environment field (checked at the source switch).
            else if let Some(pending) = st.pending_move_in.get_mut(&dst_id) {
                if unflagged_edge_source() {
                    st.stats.unflagged_edge_ingress_source_drops += 1;
                } else if header.epoch < pending.expected_epoch {
                    st.stats.stale_epoch_drops += 1;
                } else if !edge_only
                    && header.network_id != pending.network_id
                    && !pending.mesh_ids.contains(header.network_id)
                {
                    st.stats.cross_tenant_drops += 1;
                } else if pending.buffered.len() < pending.cap {
                    let frame_flags = if is_control {
                        NicFrameFlags::CONTROL_ENDPOINT
                    } else if is_dedicated_ingress {
                        NicFrameFlags::DEDICATED_INGRESS
                    } else {
                        NicFrameFlags::NORMAL
                    };
                    let frame = NicFrame {
                        header: VirtNicFrameHeader::new(frame_flags, payload.len() as u32, 0),
                        payload,
                    };
                    pending.buffered.push_back(frame);
                    st.stats.move_in_buffered_frames += 1;
                    if let Some(edge_src) = direct_edge_src {
                        st.edge_ingress_peers.record(edge_src, peer_addr);
                    }
                }
                RxAction::Handled
            }
            // Case C: Source switch straggler forwarding during bounded grace period (L4).
            else if let Some(moving) = st.moving_out.get(&dst_id)
                && now < moving.grace_until_ms
            {
                if is_edge_ingress {
                    let act = RxAction::NotifyMovedOnly {
                        target_addr: moving.target_addr,
                        target_worker_id: moving.target_worker_id,
                        target_region_id: moving.target_region_id,
                        new_epoch: moving.new_epoch,
                        home_network_id: moving.network_id,
                    };
                    st.stats.edge_ingress_moved_notified += 1;
                    act
                } else if !is_control
                    && !is_dedicated_ingress
                    && !is_egress_return
                    && header.network_id != moving.network_id
                    && !moving.mesh_ids.contains(header.network_id)
                {
                    st.stats.cross_tenant_drops += 1;
                    RxAction::Handled
                } else {
                    let data_network_id = if !is_control
                        && !is_dedicated_ingress
                        && !is_egress_return
                        && moving.mesh_ids.contains(header.network_id)
                    {
                        header.network_id
                    } else {
                        moving.network_id
                    };
                    let act = RxAction::ForwardStraggler {
                        target_addr: moving.target_addr,
                        target_worker_id: moving.target_worker_id,
                        target_region_id: moving.target_region_id,
                        new_epoch: moving.new_epoch,
                        data_network_id,
                        home_network_id: moving.network_id,
                        payload,
                    };
                    st.stats.move_out_stragglers_forwarded += 1;
                    act
                }
            } else {
                // Unknown sandbox: drop silently (no existence oracle).
                if is_edge_ingress {
                    st.stats.edge_ingress_invalid_drops += 1;
                }
                RxAction::Handled
            }
        };

        match action {
            RxAction::Handled => {}
            RxAction::ForwardStraggler {
                target_addr,
                target_worker_id,
                target_region_id,
                new_epoch,
                data_network_id,
                home_network_id,
                payload,
            } => {
                let fwd_flags = if is_control {
                    TunnelFlags::CONTROL_ENDPOINT
                } else if is_dedicated_ingress {
                    TunnelFlags::DEDICATED_INGRESS
                } else if is_egress_return {
                    TunnelFlags::EGRESS_RETURN
                } else {
                    TunnelFlags::NONE
                };

                let _ = self.send_tunnel_packet(
                    target_addr,
                    TunnelMessageType::Data,
                    fwd_flags,
                    data_network_id,
                    dst_id,
                    target_region_id,
                    new_epoch,
                    &payload,
                );

                self.send_moved_control(
                    peer_addr,
                    header.src_region_id,
                    dst_id,
                    home_network_id,
                    target_worker_id,
                    target_addr,
                    target_region_id,
                    new_epoch,
                );
            }
            RxAction::NotifyMovedOnly {
                target_addr,
                target_worker_id,
                target_region_id,
                new_epoch,
                home_network_id,
            } => {
                self.send_moved_control(
                    peer_addr,
                    header.src_region_id,
                    dst_id,
                    home_network_id,
                    target_worker_id,
                    target_addr,
                    target_region_id,
                    new_epoch,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_moved_control(
        &self,
        peer_addr: SocketAddr,
        peer_region_id: u16,
        job_id: JobId,
        home_network_id: u64,
        target_worker_id: WorkerId,
        target_addr: SocketAddr,
        target_region_id: u16,
        new_epoch: PlacementEpoch,
    ) {
        // Notify peer/edge with canonical `Moved` control frame so its cache advances!
        let moved = MovedPayload {
            new_worker_id: target_worker_id,
            new_epoch,
            new_region_id: target_region_id,
            new_worker_addr: target_addr,
        };
        let moved_bytes = moved.encode();
        if self
            .send_tunnel_packet(
                peer_addr,
                TunnelMessageType::Moved,
                TunnelFlags::NONE,
                home_network_id,
                job_id,
                peer_region_id,
                new_epoch,
                &moved_bytes,
            )
            .is_ok()
        {
            self.state.lock().unwrap().stats.moved_control_sent += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_tunnel_packet(
        &self,
        dst_addr: SocketAddr,
        msg_type: TunnelMessageType,
        flags: TunnelFlags,
        network_id: u64,
        job_id: JobId,
        dst_region_id: u16,
        epoch: PlacementEpoch,
        payload: &[u8],
    ) -> Result<(), SwitchError> {
        let hdr = TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type,
            flags,
            job_id,
            src_region_id: self.config.region_id,
            dst_region_id,
            network_id,
            epoch,
            payload_len: payload.len() as u32,
        };
        let wire =
            encode_tunnel_datagram(hdr, payload, &self.config.tunnel_crypto, &self.nonce_gen)
                .map_err(SwitchError::Tunnel)?;
        if self.config.tunnel_tx_gso && msg_type == TunnelMessageType::Data {
            let mut run = self.tunnel_tx.lock().unwrap();
            if run.count > 0 && !run.fits(dst_addr, wire.len()) {
                self.send_run(run);
                run = self.tunnel_tx.lock().unwrap();
            }
            run.push(dst_addr, &wire);
            return Ok(());
        }
        self.flush_tunnel_tx();
        match self.transport.send_to(dst_addr, &wire) {
            Ok(_) => {
                self.state.lock().unwrap().stats.tunnel_tx_datagrams += 1;
                Ok(())
            }
            Err(e) => {
                self.state.lock().unwrap().stats.tunnel_tx_failed_datagrams += 1;
                Err(SwitchError::Tunnel(e))
            }
        }
    }

    /// Send the queued tunnel datagrams ([`SwitchConfig::tunnel_tx_gso`]).
    pub(super) fn flush_tunnel_tx(&self) {
        if self.config.tunnel_tx_gso {
            self.send_run(self.tunnel_tx.lock().unwrap());
        }
    }

    pub(super) fn send_run(&self, mut run: std::sync::MutexGuard<'_, TunnelTxRun>) {
        let Some(dst) = run.dst.take() else {
            return;
        };
        let total = run.count;
        let batched = total > 1;
        let sent = if batched {
            let sent = self.transport.send_segments(dst, &run.buf, run.seg);
            debug_assert!(sent <= total, "transport sent {sent} of {total} datagrams");
            sent.min(total)
        } else {
            usize::from(self.transport.send_to(dst, &run.buf).is_ok())
        };
        run.buf.clear();
        run.count = 0;
        run.closed = false;
        drop(run);
        let mut st = self.state.lock().unwrap();
        st.stats.tunnel_tx_datagrams += sent as u64;
        st.stats.tunnel_tx_failed_datagrams += (total - sent) as u64;
        st.stats.tunnel_tx_batched_sends += u64::from(batched);
    }
}
