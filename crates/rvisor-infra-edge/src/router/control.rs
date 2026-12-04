//! Cold-packet hold queue, region blackout/peer control, and worker & inter-region frame handlers.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

use rvisor_protocol::{JobId, WorkerId};

use crate::blackout::{
    BlackoutAction, BlackoutCounters, BlackoutError, PeerRegistrationError, RegionHealthRecord,
    RegionStatusEvent, RegionTransition, derive_sandbox_ipv6,
};
use crate::packet::{ParsedPacket, parse_ip_packet};
use crate::tunnel::{
    IntraRegionFrameError, MovedPayload, TunnelFlags, TunnelHeader, TunnelMessageType,
    decode_intra_region_frame, encode_intra_region_frame_into, peek_hairpin_meta,
    seal_hairpin_frame,
};

use super::engine::{EdgeRouter, HeldPacket};
use super::relay::{PeerState, RelaySender, RxWindows};
use super::{
    DropReason, FastRouteOutcome, HoldKey, InterRegionAction, LookupResult, RemoteRegionPeer,
    RouteAction, SandboxLocation, WorkerControlAction,
};

impl EdgeRouter {
    /// Register or update a remote regional peer edge for L10 hairpin relay, enforcing
    /// blackout fencing and Pitfall #11 (a retired `(key_id, rx_key)` can never be re-registered).
    ///
    /// An unchanged transmit key and ID keep the sender identity and sequence. An unchanged
    /// receive key and ID keep the replay state. Rotating either retires the previous
    /// `(key_id, rx_key)` permanently and clears the receive replay windows.
    pub fn try_add_remote_region_peer(
        &mut self,
        peer: RemoteRegionPeer,
    ) -> Result<(), PeerRegistrationError> {
        if let Some(blackout_epoch) = self.region_health.active_blackout_epoch(peer.region_id) {
            return Err(PeerRegistrationError::RegionBlackedOut {
                region_id: peer.region_id,
                blackout_epoch,
            });
        }
        if self
            .retired_region_keys
            .get(&peer.region_id)
            .is_some_and(|retired| retired.contains(&(peer.key_id, peer.rx_key)))
        {
            return Err(PeerRegistrationError::RetiredKeyReused {
                region_id: peer.region_id,
                key_id: peer.key_id,
            });
        }
        match self.region_peers.get_mut(&peer.region_id) {
            Some(state) => {
                if state.peer.rx_key != peer.rx_key || state.peer.key_id != peer.key_id {
                    self.retired_region_keys
                        .entry(peer.region_id)
                        .or_default()
                        .insert((state.peer.key_id, state.peer.rx_key));
                    if state.peer.key_id != peer.key_id {
                        self.retired_region_key_ids
                            .entry(peer.region_id)
                            .or_default()
                            .insert(state.peer.key_id);
                    }
                    state.rx = RxWindows::default();
                }
                if state.peer.tx_key != peer.tx_key || state.peer.key_id != peer.key_id {
                    state.tx = RelaySender::new(self.config.local_region_id, &peer);
                }
                state.peer = peer;
            }
            None => {
                self.region_peers.insert(
                    peer.region_id,
                    PeerState::new(self.config.local_region_id, peer),
                );
            }
        }
        Ok(())
    }

    /// Register or update a remote regional peer edge for L10 hairpin relay. An update keeps
    /// the sender identity and sequence unless `tx_key` or `key_id` changed, and keeps the receive replay state unless `rx_key` or `key_id`
    /// changed (frames sealed under the old key no longer authenticate, so resetting is safe).
    /// A retired `(key_id, rx_key)` must never be registered again: its replay state is gone,
    /// so every frame captured under it would be accepted once more.
    ///
    /// Prefer [`Self::try_add_remote_region_peer`] when handling blackout recovery so rejected
    /// retired keys or blacked-out regions surface explicitly.
    pub fn add_remote_region_peer(&mut self, peer: RemoteRegionPeer) {
        let _ = self.try_add_remote_region_peer(peer);
    }

    /// Apply a control-plane [`RegionStatusEvent`] (`GET /v1/internal/regions/status` / `EventHub`).
    ///
    /// On [`crate::blackout::RegionState::Blackout`]:
    /// 1. Immediately evicts `event.region_id`'s outbound relay peer and permanently retires its
    ///    inbound `(key_id, rx_key)` pair so late or resurrected pre-blackout packets are dropped.
    /// 2. Immediately evicts all cached sandbox routes pointing to `event.region_id` while
    ///    preserving `highest_seen_epoch` so stale placements cannot repopulate the cache.
    /// 3. Fences `event.region_id` at `event.epoch` until a strictly higher-epoch recovery event
    ///    (`epoch > blackout_epoch`) arrives.
    pub fn apply_region_status(
        &mut self,
        event: RegionStatusEvent,
    ) -> Result<BlackoutAction, BlackoutError> {
        match self.region_health.apply(event)? {
            RegionTransition::EnteredBlackout {
                region_id, epoch, ..
            } => {
                let evicted_peer = if let Some(peer_state) = self.region_peers.remove(&region_id) {
                    self.retired_region_keys
                        .entry(region_id)
                        .or_default()
                        .insert((peer_state.peer.key_id, peer_state.peer.rx_key));
                    self.retired_region_key_ids
                        .entry(region_id)
                        .or_default()
                        .insert(peer_state.peer.key_id);
                    true
                } else {
                    false
                };

                let stale_entries: Vec<(JobId, WorkerId)> = self
                    .location_cache
                    .iter()
                    .filter(|(_, cached)| cached.location.region_id == region_id)
                    .map(|(&job_id, cached)| (job_id, cached.location.worker_id))
                    .collect();
                let evicted_routes = stale_entries.len();
                for (job_id, worker_id) in stale_entries {
                    self.remove_location_entry(job_id, worker_id);
                }
                if evicted_routes > 0 {
                    self.metrics.blackout_evicted_routes += evicted_routes as u64;
                    self.blackout_counters
                        .add_evicted_routes(evicted_routes as u64);
                }

                Ok(BlackoutAction::BlackoutApplied {
                    region_id,
                    epoch,
                    evicted_peer,
                    evicted_routes,
                })
            }
            RegionTransition::Recovered {
                region_id,
                new_state,
                epoch,
            } => Ok(BlackoutAction::Recovered {
                region_id,
                state: new_state,
                epoch,
            }),
            RegionTransition::Updated {
                region_id,
                new_state,
                epoch,
                ..
            } => Ok(BlackoutAction::Updated {
                region_id,
                state: new_state,
                epoch,
            }),
            RegionTransition::Unchanged {
                region_id,
                state,
                epoch,
            } => Ok(BlackoutAction::Unchanged {
                region_id,
                state,
                epoch,
            }),
        }
    }

    /// Return `true` if `region_id` is currently fenced in `RegionState::Blackout`.
    #[inline]
    pub fn is_region_blacked_out(&self, region_id: u16) -> bool {
        self.region_health.is_blacked_out(region_id)
    }

    /// Return the current tracked [`RegionHealthRecord`] for `region_id`, if any.
    #[inline]
    pub fn region_health(&self, region_id: u16) -> Option<RegionHealthRecord> {
        self.region_health.region_record(region_id)
    }

    /// Return a shared handle to the lock-free `Release`/`Acquire` blackout counters.
    pub fn blackout_counters(&self) -> Arc<BlackoutCounters> {
        Arc::clone(&self.blackout_counters)
    }

    pub(super) fn hold_packet(&mut self, key: HoldKey, pkt: HeldPacket) -> FastRouteOutcome {
        if self.total_held >= self.config.max_total_held {
            self.metrics.hold_overflow_drops += 1;
            return FastRouteOutcome::Dropped(DropReason::HoldQueueFull);
        }
        let queue = self.pending_holds.entry(key).or_default();
        if queue.len() >= self.config.max_held_per_key {
            self.metrics.hold_overflow_drops += 1;
            return FastRouteOutcome::Dropped(DropReason::HoldQueueFull);
        }
        queue.push_back(pkt);
        self.total_held += 1;
        self.metrics.packets_held += 1;
        FastRouteOutcome::Held(key)
    }

    /// Re-query pending cold-lookup keys, expire timed-out packets, and emit newly routable packets.
    pub fn poll_pending_holds(&mut self, now: Instant) -> Vec<RouteAction> {
        if self.pending_holds.is_empty() {
            return Vec::new();
        }
        let keys: Vec<HoldKey> = self.pending_holds.keys().copied().collect();
        let mut actions = Vec::new();

        for key in keys {
            // First expire any packets that exceeded hold_ttl.
            let mut should_remove = false;
            if let Some(q) = self.pending_holds.get_mut(&key) {
                while let Some(front) = q.front() {
                    if now.saturating_duration_since(front.received_at) >= self.config.hold_ttl {
                        q.pop_front();
                        self.total_held = self.total_held.saturating_sub(1);
                        self.metrics.hold_timeout_drops += 1;
                    } else {
                        break;
                    }
                }
                if q.is_empty() {
                    should_remove = true;
                }
            }
            if should_remove {
                self.pending_holds.remove(&key);
                continue;
            }

            // Re-check lookup readiness for this key.
            let resolved = match key {
                HoldKey::DedicatedIp(ip) => match self.dedicated_lookup.lookup_dedicated_ip(ip) {
                    LookupResult::Found(sid) => {
                        self.insert_dedicated_cache(ip, sid, now);
                        Some(true)
                    }
                    LookupResult::NotFound => Some(false),
                    LookupResult::Pending => None,
                },
                HoldKey::PortBlock { ip, block_index } => {
                    let probe_port = self
                        .config
                        .port_block_start
                        .saturating_add(block_index.saturating_mul(self.config.port_block_size));
                    match self.port_block_lookup.lookup_port_block(ip, probe_port) {
                        LookupResult::Found(sid) => {
                            self.insert_port_block_cache((ip, block_index), sid, now);
                            Some(true)
                        }
                        LookupResult::NotFound => Some(false),
                        LookupResult::Pending => None,
                    }
                }
                HoldKey::SandboxLocation(sid) => match self.location_lookup.lookup_location(sid) {
                    LookupResult::Found(loc) => {
                        self.update_location_cache(loc, now);
                        Some(true)
                    }
                    LookupResult::NotFound => Some(false),
                    LookupResult::Pending => None,
                },
            };

            let Some(found) = resolved else {
                continue;
            };

            let Some(mut queue) = self.pending_holds.remove(&key) else {
                continue;
            };
            self.total_held = self.total_held.saturating_sub(queue.len());

            if !found {
                continue;
            }

            while let Some(held) = queue.pop_front() {
                if let Some(sid) = held.pre_resolved_sandbox {
                    let mut frame = Vec::new();
                    let outcome = self.forward_to_sandbox_fast(
                        sid,
                        &held.raw_packet,
                        held.flags,
                        now,
                        &mut frame,
                    );
                    match outcome {
                        FastRouteOutcome::ForwardToWorker {
                            worker_id,
                            worker_addr,
                            job_id,
                            epoch,
                        } => {
                            self.metrics.held_packets_delivered += 1;
                            actions.push(RouteAction::ForwardToWorker {
                                worker_id,
                                worker_addr,
                                job_id,
                                epoch,
                                frame,
                            });
                        }
                        FastRouteOutcome::HairpinToRegion {
                            target_region_id,
                            peer_edge_addr,
                            job_id,
                            epoch,
                        } => {
                            self.metrics.held_packets_delivered += 1;
                            actions.push(RouteAction::HairpinToRegion {
                                target_region_id,
                                peer_edge_addr,
                                job_id,
                                epoch,
                                frame,
                            });
                        }
                        FastRouteOutcome::Held(_) | FastRouteOutcome::Dropped(_) => {}
                    }
                } else {
                    let action = self.route_internet_packet(&held.raw_packet, now);
                    if matches!(
                        action,
                        RouteAction::ForwardToWorker { .. } | RouteAction::HairpinToRegion { .. }
                    ) {
                        self.metrics.held_packets_delivered += 1;
                        actions.push(action);
                    }
                }
            }
        }

        actions
    }

    /// Handle a UDP frame received from a local worker switch (`Moved`, `UnknownSandbox`, or outbound `Data`).
    pub fn handle_worker_frame(&mut self, frame: &[u8], now: Instant) -> WorkerControlAction {
        match verify_worker_frame(frame, self.config.intra_region_key.as_ref()) {
            Ok((hdr, payload)) => self.handle_verified_worker_frame(hdr, payload, now),
            Err(reason) => WorkerControlAction::Dropped(reason),
        }
    }

    /// [`Self::handle_worker_frame`] after [`verify_worker_frame`] has accepted the frame.
    pub(crate) fn handle_verified_worker_frame(
        &mut self,
        hdr: TunnelHeader,
        payload: &[u8],
        now: Instant,
    ) -> WorkerControlAction {
        match hdr.msg_type {
            TunnelMessageType::Moved => {
                let Ok(moved) = MovedPayload::decode(payload) else {
                    return WorkerControlAction::Dropped(DropReason::InvalidTunnelFrame);
                };
                // Moved must strictly advance epoch and never point to a blacked-out region.
                if self.region_health.is_blacked_out(moved.new_region_id) {
                    self.metrics.stale_epochs_rejected += 1;
                    return WorkerControlAction::IgnoredStaleEpoch;
                }
                if let Some(&highest) = self.highest_seen_epoch.get(&hdr.job_id)
                    && moved.new_epoch <= highest
                {
                    self.metrics.stale_epochs_rejected += 1;
                    return WorkerControlAction::IgnoredStaleEpoch;
                }
                let loc = SandboxLocation {
                    job_id: hdr.job_id,
                    worker_id: moved.new_worker_id,
                    worker_addr: moved.new_worker_addr,
                    epoch: moved.new_epoch,
                    network_id: hdr.network_id,
                    region_id: moved.new_region_id,
                };
                self.update_location_cache(loc, now);
                self.metrics.moved_updates_applied += 1;

                // Release any packets held for this sandbox now that we know its new worker.
                let released = self.release_held_for_sandbox(hdr.job_id, now);
                WorkerControlAction::MovedApplied {
                    job_id: hdr.job_id,
                    new_worker_id: moved.new_worker_id,
                    new_epoch: moved.new_epoch,
                    released_actions: released,
                }
            }
            TunnelMessageType::UnknownSandbox => {
                if let Some(&highest) = self.highest_seen_epoch.get(&hdr.job_id)
                    && hdr.epoch < highest
                {
                    self.metrics.stale_epochs_rejected += 1;
                    return WorkerControlAction::IgnoredStaleEpoch;
                }
                if let Some(old) = self.location_cache.remove(&hdr.job_id)
                    && let Some(set) = self.worker_index.get_mut(&old.location.worker_id)
                {
                    set.remove(&hdr.job_id);
                    if set.is_empty() {
                        self.worker_index.remove(&old.location.worker_id);
                    }
                }
                self.metrics.unknown_sandbox_evictions += 1;
                WorkerControlAction::UnknownSandboxEvicted { job_id: hdr.job_id }
            }
            TunnelMessageType::Data => {
                let Ok(parsed) = parse_ip_packet(payload) else {
                    self.metrics.malformed_packets_dropped += 1;
                    if hdr.flags.contains(TunnelFlags::EDGE_INGRESS) {
                        self.metrics.edge_ingress_reply_drops += 1;
                    }
                    return WorkerControlAction::Dropped(DropReason::MalformedPacket);
                };
                if hdr.flags.contains(TunnelFlags::EDGE_INGRESS) {
                    let Some(ingress_addr) = self.config.edge_ingress_addr else {
                        self.metrics.edge_ingress_reply_drops += 1;
                        return WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply);
                    };
                    if ingress_addr.octets()[..6] != self.config.edge_ingress_prefix_48 {
                        self.metrics.edge_ingress_reply_drops += 1;
                        return WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply);
                    }
                    let expected_src = derive_sandbox_ipv6(self.config.data_prefix_48, hdr.job_id);
                    return match parsed {
                        ParsedPacket::Ipv6 {
                            src_ip,
                            dst_ip,
                            transport,
                            ..
                        } if src_ip == expected_src
                            && dst_ip == ingress_addr
                            && transport.is_edge_ingress_reply() =>
                        {
                            self.metrics.edge_ingress_replies_accepted += 1;
                            WorkerControlAction::EmitEdgeIngressReply {
                                payload: payload.to_vec(),
                            }
                        }
                        _ => {
                            self.metrics.edge_ingress_reply_drops += 1;
                            WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
                        }
                    };
                }
                let src_ip = parsed.src_ip();
                let explicit_remote =
                    hdr.dst_region_id != 0 && hdr.dst_region_id != self.config.local_region_id;
                let origin_region = if explicit_remote {
                    Some(hdr.dst_region_id)
                } else {
                    self.config.remote_public_ip_regions.get(&src_ip).copied()
                };

                if let Some(origin_region_id) = origin_region
                    && origin_region_id != self.config.local_region_id
                {
                    if self.region_health.is_blacked_out(origin_region_id) {
                        self.metrics.blackout_relay_drops += 1;
                        self.blackout_counters.inc_relay_drops();
                        return WorkerControlAction::Dropped(DropReason::RegionBlackedOut);
                    }
                    let Some(peer_state) = self.region_peers.get_mut(&origin_region_id) else {
                        return WorkerControlAction::Dropped(DropReason::UnknownRemoteRegion);
                    };
                    let prefix = peer_state.next_tx_prefix(self.config.local_region_id);
                    let hairpin_hdr = TunnelHeader::data(
                        hdr.job_id,
                        hdr.network_id,
                        hdr.epoch,
                        self.config.local_region_id,
                        origin_region_id,
                        hdr.flags
                            .without(TunnelFlags::AUTHENTICATED)
                            .union(TunnelFlags::HAIRPIN_OUTBOUND),
                        0,
                    );
                    match seal_hairpin_frame(&hairpin_hdr, &peer_state.tx.subkey, prefix, payload) {
                        Ok(sealed) => {
                            self.metrics.hairpin_outbound_sent += 1;
                            WorkerControlAction::HairpinToOriginRegion {
                                origin_region_id,
                                peer_edge_addr: peer_state.peer.peer_edge_addr,
                                job_id: hdr.job_id,
                                frame: sealed,
                            }
                        }
                        Err(_) => WorkerControlAction::Dropped(DropReason::InvalidTunnelFrame),
                    }
                } else {
                    WorkerControlAction::EmitToInternet {
                        payload: payload.to_vec(),
                    }
                }
            }
            TunnelMessageType::HairpinEncap => {
                WorkerControlAction::Dropped(DropReason::InvalidTunnelFrame)
            }
        }
    }

    /// Handle an L10 authenticated & encrypted UDP frame received from another region's edge.
    pub fn handle_inter_region_frame(&mut self, frame: &[u8], now: Instant) -> InterRegionAction {
        let Ok(meta) = peek_hairpin_meta(frame) else {
            self.metrics.hairpin_auth_failures += 1;
            return InterRegionAction::Dropped(DropReason::HairpinAuthFailed);
        };
        if meta.header.dst_region_id != self.config.local_region_id {
            self.metrics.hairpin_auth_failures += 1;
            return InterRegionAction::Dropped(DropReason::HairpinAuthFailed);
        }

        let src_region_id = meta.header.src_region_id;
        if self.region_health.is_blacked_out(src_region_id) {
            self.metrics.blackout_fenced_packets += 1;
            self.blackout_counters.inc_fenced_packets();
            return InterRegionAction::Dropped(DropReason::RegionBlackedOut);
        }

        let is_retired_key_id = self
            .retired_region_key_ids
            .get(&src_region_id)
            .is_some_and(|retired| retired.contains(&meta.key_id));

        let Some(peer_state) = self.region_peers.get_mut(&src_region_id) else {
            if is_retired_key_id {
                self.metrics.blackout_fenced_packets += 1;
                self.blackout_counters.inc_fenced_packets();
                return InterRegionAction::Dropped(DropReason::RegionBlackedOut);
            }
            self.metrics.hairpin_auth_failures += 1;
            return InterRegionAction::Dropped(DropReason::UnknownRemoteRegion);
        };
        if peer_state.peer.key_id != meta.key_id {
            if is_retired_key_id {
                self.metrics.blackout_fenced_packets += 1;
                self.blackout_counters.inc_fenced_packets();
                return InterRegionAction::Dropped(DropReason::RegionBlackedOut);
            }
            self.metrics.hairpin_auth_failures += 1;
            return InterRegionAction::Dropped(DropReason::HairpinAuthFailed);
        }
        let plaintext = match peer_state.rx.open(frame, &meta, &peer_state.peer.rx_key) {
            Ok(plaintext) => plaintext,
            Err(reason) => {
                if reason == DropReason::HairpinReplayRejected {
                    self.metrics.hairpin_replay_rejects += 1;
                } else {
                    self.metrics.hairpin_auth_failures += 1;
                }
                return InterRegionAction::Dropped(reason);
            }
        };
        let flags = meta.header.flags;
        if flags.contains(TunnelFlags::HAIRPIN_RETURN) {
            // Return traffic arriving from origin region -> forward to local worker hosting sandbox.
            let sid = meta.header.job_id;
            if let Some(&highest) = self.highest_seen_epoch.get(&sid)
                && meta.header.epoch < highest
            {
                self.metrics.stale_epochs_rejected += 1;
                return InterRegionAction::Dropped(DropReason::StaleEpoch);
            }
            let loc = match self.resolve_location_cached(sid, now) {
                LookupResult::Found(l) => l,
                LookupResult::NotFound => {
                    return InterRegionAction::Dropped(DropReason::LocationNotFound);
                }
                LookupResult::Pending => {
                    let key = HoldKey::SandboxLocation(sid);
                    match self.hold_packet(
                        key,
                        HeldPacket {
                            raw_packet: plaintext,
                            received_at: now,
                            flags: flags
                                .without(TunnelFlags::HAIRPIN_RETURN)
                                .without(TunnelFlags::ENCRYPTED),
                            pre_resolved_sandbox: Some(sid),
                        },
                    ) {
                        FastRouteOutcome::Held(k) => return InterRegionAction::Held { key: k },
                        FastRouteOutcome::Dropped(r) => return InterRegionAction::Dropped(r),
                        _ => return InterRegionAction::Dropped(DropReason::LocationNotFound),
                    }
                }
            };
            if loc.region_id != self.config.local_region_id {
                return InterRegionAction::Dropped(DropReason::LocationNotFound);
            }
            // Local hop (Edge -> local Worker Switch) is intra-region within `local_region_id`
            // (retaining `HAIRPIN_RETURN` while stripping the inter-region `ENCRYPTED` flag).
            let data_hdr = TunnelHeader::data(
                loc.job_id,
                loc.network_id,
                loc.epoch,
                self.config.local_region_id,
                self.config.local_region_id,
                flags.without(TunnelFlags::ENCRYPTED),
                plaintext.len() as u32,
            );
            let mut out = Vec::new();
            if encode_intra_region_frame_into(
                &data_hdr,
                &plaintext,
                self.config.intra_region_key.as_ref(),
                &mut out,
            )
            .is_err()
            {
                return InterRegionAction::Dropped(DropReason::InvalidTunnelFrame);
            }
            self.metrics.hairpin_return_received += 1;
            InterRegionAction::ForwardToWorker {
                worker_id: loc.worker_id,
                worker_addr: loc.worker_addr,
                job_id: loc.job_id,
                epoch: loc.epoch,
                frame: out,
            }
        } else if flags.contains(TunnelFlags::HAIRPIN_OUTBOUND) {
            // Outbound reply arriving from remote worker region stamped with THIS region's public IP.
            let Ok(parsed) = parse_ip_packet(&plaintext) else {
                self.metrics.malformed_packets_dropped += 1;
                return InterRegionAction::Dropped(DropReason::MalformedPacket);
            };
            let src_ip = parsed.src_ip();
            let owned_locally = match src_ip {
                IpAddr::V4(v4) => {
                    self.config.shared_egress_ips.contains(&v4)
                        || self.config.local_dedicated_ips.contains(&src_ip)
                }
                IpAddr::V6(_) => self.config.local_dedicated_ips.contains(&src_ip),
            };
            if !owned_locally {
                return InterRegionAction::Dropped(DropReason::HairpinSourceNotOwned);
            }
            self.metrics.hairpin_outbound_emitted += 1;
            InterRegionAction::EmitToInternet { payload: plaintext }
        } else {
            InterRegionAction::Dropped(DropReason::InvalidTunnelFrame)
        }
    }

    fn release_held_for_sandbox(&mut self, job_id: JobId, now: Instant) -> Vec<RouteAction> {
        let Some(mut queue) = self.pending_holds.remove(&HoldKey::SandboxLocation(job_id)) else {
            return Vec::new();
        };
        self.total_held = self.total_held.saturating_sub(queue.len());
        let mut out = Vec::new();
        while let Some(held) = queue.pop_front() {
            let mut frame = Vec::new();
            match self.forward_to_sandbox_fast(
                job_id,
                &held.raw_packet,
                held.flags,
                now,
                &mut frame,
            ) {
                FastRouteOutcome::ForwardToWorker {
                    worker_id,
                    worker_addr,
                    job_id,
                    epoch,
                } => {
                    self.metrics.held_packets_delivered += 1;
                    out.push(RouteAction::ForwardToWorker {
                        worker_id,
                        worker_addr,
                        job_id,
                        epoch,
                        frame,
                    });
                }
                FastRouteOutcome::HairpinToRegion {
                    target_region_id,
                    peer_edge_addr,
                    job_id,
                    epoch,
                } => {
                    self.metrics.held_packets_delivered += 1;
                    out.push(RouteAction::HairpinToRegion {
                        target_region_id,
                        peer_edge_addr,
                        job_id,
                        epoch,
                        frame,
                    });
                }
                _ => {}
            }
        }
        out
    }
}

/// Decode a frame from a worker switch and check its intra-region MAC (no router state).
pub(crate) fn verify_worker_frame<'a>(
    frame: &'a [u8],
    intra_region_key: Option<&[u8; 32]>,
) -> Result<(TunnelHeader, &'a [u8]), DropReason> {
    decode_intra_region_frame(frame, intra_region_key).map_err(|e| match e {
        IntraRegionFrameError::AuthenticationFailed
        | IntraRegionFrameError::MissingIntraRegionAuth
        | IntraRegionFrameError::ConflictingCryptoFlags => DropReason::IntraRegionAuthFailed,
        _ => DropReason::InvalidTunnelFrame,
    })
}
