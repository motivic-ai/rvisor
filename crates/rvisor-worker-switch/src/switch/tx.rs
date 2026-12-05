use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};

use crate::address::{IPPROTO_ICMPV6, TransportMeta, parse_ip_packet_with_gso, tcp_flags};
use crate::gso::segment_tcp_gso;
use crate::hold::{HeldItem, HeldPayload, HoldKey};
use crate::location::{LocationAnswer, MeshSet};
use crate::nic::{NicFrame, NicFrameFlags, NicPort, TxWake};
use crate::policy::{EgressDecision, validate_egress_source};
use crate::tunnel::{TunnelFlags, TunnelMessageType};

use super::state::{CheckedOutHoldGuard, MAX_HOLD_DEADLINE_MS, SwitchState, dequeue_tx};
use super::{EgressPacket, EgressRefusal, Switch};

impl Switch {
    /// Drain one TX batch from each ready sandbox and each polled port, arming every ring that
    /// comes up empty. Rings still holding frames stay on `ready`. Also returns whether a polled
    /// port filled its batch, i.e. may hold more.
    pub(super) fn service_tx(&self, ready: &mut Vec<JobId>) -> (usize, bool) {
        let now = self.clock.now_ms();
        let max = self.config.tx_batch_size.max(1);
        let mut drained = Vec::new();
        let mut polled_full = false;
        {
            let mut guard = self.state.lock().unwrap();
            let st = &mut *guard;
            st.moving_out.retain(|_, m| now < m.grace_until_ms);
            let mut fenced = 0u64;
            ready.retain(|id| {
                let Some(sb) = st.sandboxes.get_mut(id) else {
                    return false;
                };
                let n = dequeue_tx(sb, max, now, &mut fenced, &mut drained);
                sb.scheduled = n >= max || sb.nic.arm_tx_wakeup() == TxWake::Pending;
                sb.scheduled
            });
            for id in &st.polled {
                if let Some(sb) = st.sandboxes.get(id) {
                    polled_full |= dequeue_tx(sb, max, now, &mut fenced, &mut drained) >= max;
                }
            }
            st.stats.lease_fenced_drops += fenced;
        }
        (self.process_tx_batches(drained, now), polled_full)
    }

    /// Drain and process TX batches from all registered local sandboxes.
    ///
    /// # Concurrency
    ///
    /// Part of the single-caller dataplane contract shared with [`Self::run`], [`Self::poll_once`],
    /// and [`Self::poll_tunnel_rx`]: call from only one thread at a time and never concurrently
    /// with [`Self::run`]. Per-destination FIFO ordering of held frames and the settle-before-hold
    /// hand-off of settled IDs rely on a single dataplane caller.
    pub fn poll_sandbox_tx(&self) -> usize {
        let now = self.clock.now_ms();
        let tx_batch_size = self.config.tx_batch_size;

        // Drain under the switch lock with the inline lease check; process after releasing it.
        let mut drained_batches: Vec<(JobId, Vec<NicFrame>)> = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            // Garbage-collect expired straggler entries periodically.
            st.moving_out.retain(|_, m| now < m.grace_until_ms);

            let mut fenced_drops = 0u64;
            for sb in st.sandboxes.values() {
                dequeue_tx(
                    sb,
                    tx_batch_size,
                    now,
                    &mut fenced_drops,
                    &mut drained_batches,
                );
            }
            st.stats.lease_fenced_drops += fenced_drops;
            let _ = self.notify_expired_leases(&mut st, now);
        }
        self.process_tx_batches(drained_batches, now)
    }

    pub(super) fn process_tx_batches(
        &self,
        drained: Vec<(JobId, Vec<NicFrame>)>,
        now: u64,
    ) -> usize {
        let mut processed = 0usize;
        for (src_id, batch) in drained {
            for frame in batch {
                processed += 1;
                self.process_sandbox_tx_frame(src_id, frame, now);
            }
        }
        self.flush_tunnel_tx();
        processed
    }

    pub(super) fn process_sandbox_tx_frame(&self, src_id: JobId, frame: NicFrame, now: u64) {
        let is_gso = frame.header.flags.is_gso() || frame.header.gso_mss > 0;
        let Some(parsed) = parse_ip_packet_with_gso(&frame.payload, is_gso) else {
            return;
        };

        // 1. Control-endpoint prefix is NEVER reachable from any sandbox.
        if let IpAddr::V6(dst_v6) = parsed.dst_ip
            && self.config.address_config.is_control_ipv6(dst_v6)
        {
            self.state.lock().unwrap().stats.control_prefix_drops += 1;
            return;
        }

        // Check TX rate limit and grab sender metadata under lock.
        let (src_gen, src_tenant, src_network, src_ipv6) = {
            let mut st = self.state.lock().unwrap();
            let Some(sb) = st.sandboxes.get_mut(&src_id) else {
                return;
            };
            if now >= sb.lease_deadline_ms {
                st.stats.lease_fenced_drops += 1;
                return;
            }
            if !sb.tx_limiter.allow(frame.payload.len() as u64, 1, now) {
                st.stats.rate_limited_drops += 1;
                return;
            }
            sb.activity.record_tx(now, 1);
            (sb.registration_gen, sb.tenant_id, sb.network_id, sb.ipv6)
        };

        // 2. DNS proxy interception (UDP/53 & TCP/53 to configured switch DNS IP).
        if self.config.address_config.is_dns_proxy_ip(parsed.dst_ip) {
            match parsed.transport {
                TransportMeta::Udp {
                    src_port,
                    dst_port: 53,
                    payload_offset,
                    payload_len,
                } => {
                    self.handle_udp_dns_query(
                        src_id,
                        src_gen,
                        parsed.dst_ip,
                        parsed.src_ip,
                        src_port,
                        payload_offset,
                        payload_len,
                        frame,
                        now,
                        None,
                    );
                    return;
                }
                TransportMeta::Tcp { dst_port: 53, .. } => {
                    self.handle_tcp_dns_packet(
                        src_id,
                        src_tenant,
                        src_network,
                        &parsed,
                        &frame.payload,
                        now,
                    );
                    return;
                }
                _ => {}
            }
        }

        // 3. Internal sandbox-to-sandbox IPv6 forwarding (`private_prefix`).
        if let IpAddr::V6(dst_v6) = parsed.dst_ip
            && let Some(dst_id) = self.config.address_config.decode_sandbox_ipv6(dst_v6)
        {
            // Prevent a compromised warden from spoofing another sandbox's private IPv6 source.
            if parsed.src_ip != IpAddr::V6(src_ipv6) {
                self.state.lock().unwrap().stats.spoofed_egress_drops += 1;
                return;
            }
            self.forward_sandbox_to_sandbox(src_id, src_gen, dst_id, frame, now, None);
            return;
        }

        // 4. Edge-ingress replies (`edge_ingress_prefix`), before external egress.
        if let IpAddr::V6(dst_v6) = parsed.dst_ip
            && self.config.address_config.is_edge_ingress_ipv6(dst_v6)
        {
            self.handle_edge_ingress_reply(src_id, src_network, src_ipv6, dst_v6, &parsed, frame);
            return;
        }

        // 5. External egress (IPv4 or non-private IPv6): validate source block + policy!
        self.handle_external_egress(src_id, src_network, &parsed, frame, now);
    }

    pub(super) fn quotes_edge_request(
        packet: &[u8],
        edge_ip: Ipv6Addr,
        sandbox_ip: Ipv6Addr,
    ) -> bool {
        // Use the wire payload length, even when the NIC frame carries trailing bytes.
        let payload_len = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
        let Some(quote) = packet.get(40 + 8..40 + payload_len) else {
            return false;
        };
        quote.len() >= 40
            && quote[0] >> 4 == 6
            && quote[8..24] == edge_ip.octets()
            && quote[24..40] == sandbox_ip.octets()
            && !(quote.len() > 40
                && quote[6] == IPPROTO_ICMPV6
                && matches!(quote[40], 0..=127 | 137))
    }

    pub(super) fn handle_edge_ingress_reply(
        &self,
        src_id: JobId,
        src_network: u64,
        src_ipv6: Ipv6Addr,
        dst_v6: Ipv6Addr,
        parsed: &crate::address::ParsedIpPacket,
        frame: NicFrame,
    ) {
        if parsed.src_ip != IpAddr::V6(src_ipv6) {
            self.state.lock().unwrap().stats.spoofed_egress_drops += 1;
            return;
        }

        match parsed.transport {
            TransportMeta::Tcp { flags, .. } => {
                if (flags & tcp_flags::SYN) != 0 && (flags & tcp_flags::ACK) == 0 {
                    self.state
                        .lock()
                        .unwrap()
                        .stats
                        .edge_ingress_reply_syn_drops += 1;
                    return;
                }
            }
            TransportMeta::Icmp {
                icmp_type: 1..=4, ..
            } if parsed.proto == IPPROTO_ICMPV6
                && Self::quotes_edge_request(&frame.payload, dst_v6, src_ipv6) => {}
            _ => {
                self.state
                    .lock()
                    .unwrap()
                    .stats
                    .edge_ingress_reply_proto_drops += 1;
                return;
            }
        }

        let (peer_addr, used_fallback, sb_epoch) = {
            let mut st = self.state.lock().unwrap();
            let (peer_addr, used_fallback) = match st.edge_ingress_peers.get(dst_v6) {
                Some(addr) => (addr, false),
                None => {
                    let configured = self
                        .config
                        .edge_ingress_reply_addr
                        .or_else(|| self.config.edge_addrs.get(&self.config.region_id).copied())
                        .or(self.config.default_edge_addr)
                        .filter(|addr| self.config.authenticated_edges.contains(addr));
                    let Some(addr) = configured else {
                        st.stats.edge_ingress_reply_unknown_peer_drops += 1;
                        return;
                    };
                    (addr, true)
                }
            };
            let Some(sb_epoch) = st.sandboxes.get(&src_id).map(|sb| sb.epoch) else {
                return;
            };
            (peer_addr, used_fallback, sb_epoch)
        };

        let segments = segment_tcp_gso(&frame);
        if segments.len() > 1 {
            self.state.lock().unwrap().stats.gso_segments_emitted += segments.len() as u64;
        }
        for seg in segments {
            if self
                .send_tunnel_packet(
                    peer_addr,
                    TunnelMessageType::Data,
                    TunnelFlags::EDGE_INGRESS,
                    src_network,
                    src_id,
                    self.config.region_id,
                    sb_epoch,
                    &seg,
                )
                .is_ok()
            {
                let mut st = self.state.lock().unwrap();
                st.stats.edge_ingress_reply_forwarded += 1;
                if used_fallback {
                    st.stats.edge_ingress_reply_fallback_sends += 1;
                }
            }
        }
    }

    pub(super) fn resolve_sandbox_network(
        &self,
        id: JobId,
        requester: JobId,
        now: u64,
    ) -> Option<(ProjectId, u32, u64, MeshSet)> {
        self.resolve_sandbox_network_or_pending(id, requester, now, |_| {})
    }

    pub(super) fn resolve_sandbox_network_or_pending(
        &self,
        id: JobId,
        requester: JobId,
        now: u64,
        on_pending: impl FnOnce(JobId),
    ) -> Option<(ProjectId, u32, u64, MeshSet)> {
        {
            let st = self.state.lock().unwrap();
            if let Some(sb) = st.sandboxes.get(&id) {
                return Some((sb.tenant_id, sb.environment_id, sb.network_id, sb.mesh_ids));
            }
            if let Some(m) = st.moving_out.get(&id)
                && now < m.grace_until_ms
            {
                return Some((m.tenant_id, m.environment_id, m.network_id, m.mesh_ids));
            }
            if let Some(cached) = st.location_cache.get(id, now) {
                return Some((
                    cached.tenant_id,
                    cached.environment_id,
                    cached.network_id,
                    cached.mesh_ids,
                ));
            }
        }
        match self.locations.lookup_or_pending_for(id, requester) {
            LocationAnswer::Found(loc) => {
                self.state.lock().unwrap().location_cache.upsert(loc, now);
                Some((
                    loc.tenant_id,
                    loc.environment_id,
                    loc.network_id,
                    loc.mesh_ids,
                ))
            }
            LocationAnswer::Pending => {
                on_pending(id);
                None
            }
            LocationAnswer::Absent => None,
        }
    }

    pub(super) fn forward_sandbox_to_sandbox(
        &self,
        src_id: JobId,
        src_gen: u64,
        dst_id: JobId,
        frame: NicFrame,
        now: u64,
        mut held: Option<(CheckedOutHoldGuard<'_>, u64)>,
    ) -> bool {
        enum PeerAccess {
            Denied,
            Direct,
            Mesh(u64),
        }

        enum RouteDecision {
            LocalDeliver(Arc<dyn NicPort>),
            TunnelTo {
                worker_addr: SocketAddr,
                region_id: u16,
                epoch: PlacementEpoch,
                tunnel_network_id: u64,
            },
            DropSilent,
        }

        let is_held = held.is_some();
        let finish_held =
            |st: &mut SwitchState, held: &mut Option<(CheckedOutHoldGuard<'_>, u64)>| {
                if let Some((guard, _)) = held.take() {
                    guard.finish(st);
                }
            };

        let decision = {
            let mut st = self.state.lock().unwrap();
            let Some(src_sb) = st
                .sandboxes
                .get(&src_id)
                .filter(|sb| sb.registration_gen == src_gen)
            else {
                if is_held {
                    finish_held(&mut st, &mut held);
                    st.stats.location_hold_unregister_drops += 1;
                }
                return false;
            };
            if now >= src_sb.lease_deadline_ms {
                finish_held(&mut st, &mut held);
                st.stats.lease_fenced_drops += 1;
                return false;
            }
            let src_network = src_sb.network_id;

            let check_peer = |peer_tenant: ProjectId,
                              peer_env: u32,
                              peer_net: u64,
                              peer_meshes: &MeshSet,
                              st: &SwitchState|
             -> PeerAccess {
                if src_network == peer_net {
                    return PeerAccess::Direct;
                }
                let Some(src) = st.sandboxes.get(&src_id) else {
                    return PeerAccess::Denied;
                };
                if src.tenant_id != peer_tenant || src.environment_id != peer_env {
                    return PeerAccess::Denied;
                }
                match src.mesh_ids.first_shared(peer_meshes) {
                    Some(mesh_id) => PeerAccess::Mesh(mesh_id),
                    None => PeerAccess::Denied,
                }
            };

            // Fast path: destination is a local sandbox on this worker!
            if let Some(dst) = st.sandboxes.get(&dst_id) {
                let dst_deadline = dst.lease_deadline_ms;
                let access = if src_network == dst.network_id {
                    PeerAccess::Direct
                } else {
                    check_peer(
                        dst.tenant_id,
                        dst.environment_id,
                        dst.network_id,
                        &dst.mesh_ids,
                        &st,
                    )
                };
                if matches!(access, PeerAccess::Denied) {
                    finish_held(&mut st, &mut held);
                    st.stats.cross_tenant_drops += 1;
                    RouteDecision::DropSilent
                } else if now >= dst_deadline {
                    finish_held(&mut st, &mut held);
                    st.stats.lease_fenced_drops += 1;
                    RouteDecision::DropSilent
                } else {
                    let dst = st.sandboxes.get_mut(&dst_id).unwrap();
                    if !dst.rx_limiter.allow(frame.payload.len() as u64, 1, now) {
                        finish_held(&mut st, &mut held);
                        st.stats.rate_limited_drops += 1;
                        RouteDecision::DropSilent
                    } else {
                        dst.activity.record_rx(now, 1);
                        let dst_nic = Arc::clone(&dst.nic);
                        finish_held(&mut st, &mut held);
                        st.stats.local_forwarded_frames += 1;
                        if matches!(access, PeerAccess::Mesh(_)) {
                            st.stats.mesh_forwarded_frames += 1;
                        }
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::LocalDeliver(dst_nic)
                    }
                }
            } else if let Some(moving) = st.moving_out.get(&dst_id)
                && now < moving.grace_until_ms
            {
                let (addr, reg, ep) = (
                    moving.target_addr,
                    moving.target_region_id,
                    moving.new_epoch,
                );
                let access = if src_network == moving.network_id {
                    PeerAccess::Direct
                } else {
                    check_peer(
                        moving.tenant_id,
                        moving.environment_id,
                        moving.network_id,
                        &moving.mesh_ids,
                        &st,
                    )
                };
                finish_held(&mut st, &mut held);
                match access {
                    PeerAccess::Denied => {
                        st.stats.cross_tenant_drops += 1;
                        RouteDecision::DropSilent
                    }
                    PeerAccess::Direct => {
                        st.stats.move_out_stragglers_forwarded += 1;
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::TunnelTo {
                            worker_addr: addr,
                            region_id: reg,
                            epoch: ep,
                            tunnel_network_id: src_network,
                        }
                    }
                    PeerAccess::Mesh(mesh_id) => {
                        st.stats.move_out_stragglers_forwarded += 1;
                        st.stats.mesh_forwarded_frames += 1;
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::TunnelTo {
                            worker_addr: addr,
                            region_id: reg,
                            epoch: ep,
                            tunnel_network_id: mesh_id,
                        }
                    }
                }
            } else if let Some(cached) = st.location_cache.get_ref(dst_id, now) {
                let (addr, reg, ep) = (cached.worker_addr, cached.region_id, cached.epoch);
                let access = if src_network == cached.network_id {
                    PeerAccess::Direct
                } else {
                    check_peer(
                        cached.tenant_id,
                        cached.environment_id,
                        cached.network_id,
                        &cached.mesh_ids,
                        &st,
                    )
                };
                finish_held(&mut st, &mut held);
                match access {
                    PeerAccess::Denied => {
                        st.stats.cross_tenant_drops += 1;
                        RouteDecision::DropSilent
                    }
                    PeerAccess::Direct => {
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::TunnelTo {
                            worker_addr: addr,
                            region_id: reg,
                            epoch: ep,
                            tunnel_network_id: src_network,
                        }
                    }
                    PeerAccess::Mesh(mesh_id) => {
                        st.stats.mesh_forwarded_frames += 1;
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::TunnelTo {
                            worker_addr: addr,
                            region_id: reg,
                            epoch: ep,
                            tunnel_network_id: mesh_id,
                        }
                    }
                }
            } else {
                // Drop lock to query LocationLookup
                drop(st);
                let answer = self.locations.lookup_or_pending_for(dst_id, src_id);
                let mut st = self.state.lock().unwrap();
                match answer {
                    LocationAnswer::Found(loc) => {
                        st.location_cache.upsert(loc, now);
                        let Some(src_sb) = st
                            .sandboxes
                            .get(&src_id)
                            .filter(|sb| sb.registration_gen == src_gen)
                        else {
                            if is_held {
                                finish_held(&mut st, &mut held);
                                st.stats.location_hold_unregister_drops += 1;
                            }
                            return false;
                        };
                        if now >= src_sb.lease_deadline_ms {
                            finish_held(&mut st, &mut held);
                            st.stats.lease_fenced_drops += 1;
                            return false;
                        }
                        let access = if src_network == loc.network_id {
                            PeerAccess::Direct
                        } else {
                            check_peer(
                                loc.tenant_id,
                                loc.environment_id,
                                loc.network_id,
                                &loc.mesh_ids,
                                &st,
                            )
                        };
                        finish_held(&mut st, &mut held);
                        match access {
                            PeerAccess::Denied => {
                                st.stats.cross_tenant_drops += 1;
                                RouteDecision::DropSilent
                            }
                            PeerAccess::Direct => {
                                if is_held {
                                    st.stats.location_hold_released += 1;
                                }
                                RouteDecision::TunnelTo {
                                    worker_addr: loc.worker_addr,
                                    region_id: loc.region_id,
                                    epoch: loc.epoch,
                                    tunnel_network_id: src_network,
                                }
                            }
                            PeerAccess::Mesh(mesh_id) => {
                                st.stats.mesh_forwarded_frames += 1;
                                if is_held {
                                    st.stats.location_hold_released += 1;
                                }
                                RouteDecision::TunnelTo {
                                    worker_addr: loc.worker_addr,
                                    region_id: loc.region_id,
                                    epoch: loc.epoch,
                                    tunnel_network_id: mesh_id,
                                }
                            }
                        }
                    }
                    LocationAnswer::Absent => {
                        finish_held(&mut st, &mut held);
                        st.stats.location_miss_drops += 1;
                        return false;
                    }
                    LocationAnswer::Pending => {
                        if self.config.location_hold_ms == 0 {
                            finish_held(&mut st, &mut held);
                            st.stats.location_miss_drops += 1;
                            return false;
                        }
                        let Some(src_sb) = st
                            .sandboxes
                            .get(&src_id)
                            .filter(|sb| sb.registration_gen == src_gen)
                        else {
                            if is_held {
                                finish_held(&mut st, &mut held);
                                st.stats.location_hold_unregister_drops += 1;
                            }
                            return false;
                        };
                        if now >= src_sb.lease_deadline_ms {
                            finish_held(&mut st, &mut held);
                            st.stats.lease_fenced_drops += 1;
                            return false;
                        }
                        return match held.take() {
                            Some((guard, deadline_ms)) => {
                                if now >= deadline_ms {
                                    guard.finish(&mut st);
                                    st.stats.location_hold_expired_drops += 1;
                                    false
                                } else {
                                    guard.rehold(
                                        &mut st,
                                        HeldItem {
                                            src_id,
                                            src_gen,
                                            waiting_on: HoldKey::Location(dst_id),
                                            deadline_ms,
                                            frame,
                                            payload: HeldPayload::Data { dst_id },
                                        },
                                        true,
                                    );
                                    true
                                }
                            }
                            None => {
                                let deadline_ms = now
                                    .saturating_add(self.config.location_hold_ms)
                                    .min(MAX_HOLD_DEADLINE_MS);
                                if st.hold_queue.push_new(HeldItem {
                                    src_id,
                                    src_gen,
                                    waiting_on: HoldKey::Location(dst_id),
                                    deadline_ms,
                                    frame,
                                    payload: HeldPayload::Data { dst_id },
                                }) {
                                    st.stats.location_held_frames += 1;
                                    self.sync_earliest_hold_deadline(&st);
                                } else {
                                    st.stats.location_hold_overflow_drops += 1;
                                }
                                false
                            }
                        };
                    }
                }
            }
        };

        match decision {
            RouteDecision::LocalDeliver(dst_nic) => {
                // Same-worker fast path preserves 64 KiB GSO frames without segmenting!
                let mut forwarded = frame;
                forwarded.header.flags = forwarded
                    .header
                    .flags
                    .union(NicFrameFlags::CSUM_RX_VERIFIED);
                let _ = dst_nic.rx_enqueue(forwarded);
            }
            RouteDecision::TunnelTo {
                worker_addr,
                region_id,
                epoch,
                tunnel_network_id,
            } => {
                // Inner TCP GSO segmentation before UDP tunnel encapsulation!
                let segments = segment_tcp_gso(&frame);
                if segments.len() > 1 {
                    self.state.lock().unwrap().stats.gso_segments_emitted += segments.len() as u64;
                }
                for seg in segments {
                    let _ = self.send_tunnel_packet(
                        worker_addr,
                        TunnelMessageType::Data,
                        TunnelFlags::NONE,
                        tunnel_network_id,
                        dst_id,
                        region_id,
                        epoch,
                        &seg,
                    );
                }
            }
            RouteDecision::DropSilent => {}
        }
        false
    }

    pub(super) fn handle_external_egress(
        &self,
        src_id: JobId,
        src_network: u64,
        parsed: &crate::address::ParsedIpPacket,
        frame: NicFrame,
        now: u64,
    ) {
        // Destinations no tenant rule can allow, then the worker-registered source and the
        // sandbox's egress policy.
        let (target_region_id, sandbox_epoch, packets_to_send) = {
            let mut st = self.state.lock().unwrap();
            match self.config.refused_egress(parsed) {
                Some(EgressRefusal::Denied) => {
                    return st.stats.egress_denied_destination_drops += 1;
                }
                Some(EgressRefusal::ProtectedRange) => {
                    return st.stats.egress_protected_range_drops += 1;
                }
                None => {}
            }
            let Some(sb) = st.sandboxes.get_mut(&src_id) else {
                return;
            };

            let target_region = match validate_egress_source(
                parsed,
                &sb.egress_blocks,
                &sb.dedicated_ingress_ips,
            ) {
                Ok(region) => region,
                Err(_) => {
                    st.stats.spoofed_egress_drops += 1;
                    return;
                }
            };

            let (epoch, tenant_id) = (sb.epoch, sb.tenant_id);
            let decision = sb
                .policy_engine
                .evaluate_egress(parsed, frame.payload.clone(), now);
            match decision {
                EgressDecision::Allow(mut pkts) => {
                    // Enforce per-sandbox external egress bandwidth cap only after source
                    // validation and egress policy allow the packets (so spoofed or policy-denied
                    // packets never burn bandwidth tokens, and released split-SNI packets are
                    // accounted accurately). Fast path when uncapped is a single relaxed atomic
                    // load with zero allocations.
                    if sb.egress_bandwidth.is_capped() {
                        let bucket = &sb.egress_bandwidth;
                        let mut dropped_frames = 0u64;
                        let mut dropped_bytes = 0u64;
                        pkts.retain(|pkt| {
                            let len = pkt.len() as u64;
                            if bucket.try_consume(len, now) {
                                true
                            } else {
                                dropped_frames += 1;
                                dropped_bytes += len;
                                false
                            }
                        });
                        if dropped_frames > 0 {
                            st.stats.egress_bandwidth_throttled_drops += dropped_frames;
                            st.stats.egress_bandwidth_throttled_bytes += dropped_bytes;
                        }
                        if pkts.is_empty() {
                            return;
                        }
                    }

                    if let Some(uplink) = self.egress_uplink.get() {
                        if !uplink.is_running() {
                            st.stats.egress_uplink_down_drops += pkts.len() as u64;
                            return;
                        }
                        st.stats.egress_uplink_frames += pkts.len() as u64;
                        for pkt in pkts {
                            let mut header = frame.header;
                            header.payload_len = pkt.len() as u32;
                            uplink.send(
                                src_id,
                                tenant_id,
                                NicFrame {
                                    header,
                                    payload: pkt,
                                },
                            );
                        }
                        return;
                    }
                    (target_region, epoch, pkts)
                }
                EgressDecision::Hold => return,
                EgressDecision::Deny(_) => {
                    st.stats.egress_policy_drops += 1;
                    return;
                }
            }
        };

        let edge_addr = self
            .config
            .edge_addrs
            .get(&target_region_id)
            .copied()
            .or(self.config.default_edge_addr);

        let is_gso = frame.header.flags.is_gso() || frame.header.gso_mss > 0;
        for pkt in packets_to_send {
            let segments = if is_gso {
                let gso_frame = NicFrame {
                    header: frame.header,
                    payload: pkt,
                };
                let segs = segment_tcp_gso(&gso_frame);
                if segs.len() > 1 {
                    self.state.lock().unwrap().stats.gso_segments_emitted += segs.len() as u64;
                }
                segs
            } else {
                vec![pkt]
            };

            for seg in segments {
                if let Some(edge) = edge_addr {
                    let _ = self.send_tunnel_packet(
                        edge,
                        TunnelMessageType::Data,
                        TunnelFlags::EGRESS_OUTBOUND,
                        src_network,
                        src_id,
                        target_region_id,
                        sandbox_epoch,
                        &seg,
                    );
                }
                if let Some(sink) = &self.egress_sink {
                    sink.on_egress(EgressPacket {
                        job_id: src_id,
                        target_region_id,
                        payload: seg,
                    });
                }
                let mut st = self.state.lock().unwrap();
                st.stats.egress_forwarded_datagrams += 1;
                if edge_addr.is_none() && self.egress_sink.is_none() {
                    st.stats.egress_no_route_drops += 1;
                }
            }
        }
    }
}
