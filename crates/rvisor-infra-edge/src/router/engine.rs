//! Core [`EdgeRouter`] struct, bounded caches, and fast-path L3/L4 routing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Instant;

use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};

use crate::blackout::{
    BlackoutCounters, RegionHealthTracker, extract_home_region_from_any_prefix,
    extract_job_id_from_ipv6,
};
use crate::control_stream::extract_sandbox_from_control_ipv6;
use crate::packet::{Ipv4TransportInfo, ParsedPacket, parse_ip_packet};
use crate::tunnel::{
    TunnelFlags, TunnelHeader, encode_intra_region_frame_into, seal_hairpin_frame,
};

use super::relay::PeerState;
use super::{
    DedicatedIpLookup, DropReason, EdgeRouterConfig, EdgeRouterMetrics, FastRouteOutcome, HoldKey,
    LocationLookup, LookupResult, PortBlockLookup, RouteAction, SandboxLocation,
};

#[derive(Clone, Debug)]
pub(super) struct CachedBinding<T> {
    pub(super) value: T,
    pub(super) expires_at: Instant,
}

#[derive(Clone, Debug)]
pub(super) struct CachedLocation {
    pub(super) location: SandboxLocation,
    pub(super) expires_at: Instant,
}

#[derive(Clone, Debug)]
pub(super) struct HeldPacket {
    pub(super) raw_packet: Vec<u8>,
    pub(super) received_at: Instant,
    pub(super) flags: TunnelFlags,
    /// Used when already decrypted from an L10 hairpin return frame.
    pub(super) pre_resolved_sandbox: Option<JobId>,
}

/// Stateless L3/L4 edge router with monotonic-epoch caching, cold-lookup hold,
/// membership eviction, and L10 authenticated cross-region hairpin relay.
pub struct EdgeRouter {
    pub(super) config: EdgeRouterConfig,
    pub(super) dedicated_lookup: Arc<dyn DedicatedIpLookup>,
    pub(super) port_block_lookup: Arc<dyn PortBlockLookup>,
    pub(super) location_lookup: Arc<dyn LocationLookup>,

    pub(super) dedicated_cache: HashMap<IpAddr, CachedBinding<JobId>>,
    pub(super) port_block_cache: HashMap<(Ipv4Addr, u16), CachedBinding<JobId>>,
    pub(super) location_cache: HashMap<JobId, CachedLocation>,
    pub(super) highest_seen_epoch: HashMap<JobId, PlacementEpoch>,
    pub(super) worker_index: HashMap<WorkerId, HashSet<JobId>>,

    pub(super) pending_holds: HashMap<HoldKey, VecDeque<HeldPacket>>,
    pub(super) total_held: usize,

    pub(super) region_peers: HashMap<u16, PeerState>,
    pub(super) region_health: RegionHealthTracker,
    pub(super) retired_region_keys: HashMap<u16, HashSet<(u16, [u8; 32])>>,
    pub(super) retired_region_key_ids: HashMap<u16, HashSet<u16>>,
    pub(super) blackout_counters: Arc<BlackoutCounters>,
    pub(super) metrics: EdgeRouterMetrics,
}

impl EdgeRouter {
    /// Construct a new [`EdgeRouter`].
    pub fn new(
        config: EdgeRouterConfig,
        dedicated_lookup: Arc<dyn DedicatedIpLookup>,
        port_block_lookup: Arc<dyn PortBlockLookup>,
        location_lookup: Arc<dyn LocationLookup>,
    ) -> Self {
        Self {
            config,
            dedicated_lookup,
            port_block_lookup,
            location_lookup,
            dedicated_cache: HashMap::new(),
            port_block_cache: HashMap::new(),
            location_cache: HashMap::new(),
            highest_seen_epoch: HashMap::new(),
            worker_index: HashMap::new(),
            pending_holds: HashMap::new(),
            total_held: 0,
            region_peers: HashMap::new(),
            region_health: RegionHealthTracker::new(),
            retired_region_keys: HashMap::new(),
            retired_region_key_ids: HashMap::new(),
            blackout_counters: Arc::new(BlackoutCounters::new()),
            metrics: EdgeRouterMetrics::default(),
        }
    }

    #[inline]
    pub(super) fn max_cache_entries(&self) -> usize {
        self.config.max_cache_entries.max(1)
    }

    /// Zero-allocation `O(1)` extraction of a destination sandbox IPv6's home `region_id` hint
    /// under either `config.data_prefix_48` or `config.control_prefix_48`.
    #[inline]
    pub const fn home_region_hint_for_ipv6(&self, addr: Ipv6Addr) -> Option<u16> {
        extract_home_region_from_any_prefix(
            self.config.data_prefix_48,
            self.config.control_prefix_48,
            self.config.job_id_region_partition,
            addr,
        )
    }

    /// Zero-allocation `O(1)` extraction of a [`JobId`]'s home `region_id` hint.
    #[inline]
    pub const fn home_region_hint_for_job(&self, job_id: JobId) -> u16 {
        self.config
            .job_id_region_partition
            .home_region_of_job(job_id)
    }

    /// Register a remote public IP as belonging to `origin_region_id` for L10 outbound hairpin.
    pub fn register_remote_public_ip(&mut self, ip: IpAddr, origin_region_id: u16) {
        self.config
            .remote_public_ip_regions
            .insert(ip, origin_region_id);
    }

    /// Return a snapshot of current metrics.
    pub fn metrics(&self) -> EdgeRouterMetrics {
        self.metrics.clone()
    }

    /// Return the local region ID.
    pub fn local_region_id(&self) -> u16 {
        self.config.local_region_id
    }

    /// Return the configured `(udp_recv_buf_bytes, udp_send_buf_bytes)` for [`super::EdgeUdpNode`] sockets.
    pub fn udp_socket_buffer_sizes(&self) -> (usize, usize) {
        (
            self.config.udp_recv_buf_bytes,
            self.config.udp_send_buf_bytes,
        )
    }

    /// Return the configured [`EdgeRouterConfig::tunnel_rx_batch`], at least `1`.
    pub fn tunnel_rx_batch(&self) -> usize {
        self.config.tunnel_rx_batch.max(1)
    }

    /// Return the configured intra-region RVTN v2 HMAC key, if any.
    pub(crate) fn intra_region_key(&self) -> Option<[u8; 32]> {
        self.config.intra_region_key
    }

    pub(crate) fn validate_config(&self) -> Result<(), &'static str> {
        self.config.validate()
    }

    /// Return the number of currently held packets waiting for cold lookups.
    pub fn held_packet_count(&self) -> usize {
        self.total_held
    }

    /// Look up the currently cached location for `job_id` (if valid and unexpired).
    pub fn cached_location(&self, job_id: JobId, now: Instant) -> Option<&SandboxLocation> {
        self.location_cache
            .get(&job_id)
            .filter(|e| e.expires_at > now)
            .map(|e| &e.location)
    }

    pub(super) fn remove_location_entry(&mut self, job_id: JobId, worker_id: WorkerId) {
        self.location_cache.remove(&job_id);
        if let Some(set) = self.worker_index.get_mut(&worker_id) {
            set.remove(&job_id);
            if set.is_empty() {
                self.worker_index.remove(&worker_id);
            }
        }
    }

    pub(super) fn insert_dedicated_cache(&mut self, ip: IpAddr, job_id: JobId, now: Instant) {
        let cap = self.max_cache_entries();
        if !self.dedicated_cache.contains_key(&ip) && self.dedicated_cache.len() >= cap {
            self.dedicated_cache.retain(|_, v| v.expires_at > now);
            if self.dedicated_cache.len() >= cap
                && let Some(&evict_key) = self
                    .dedicated_cache
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k)
            {
                self.dedicated_cache.remove(&evict_key);
            }
        }
        self.dedicated_cache.insert(
            ip,
            CachedBinding {
                value: job_id,
                expires_at: now + self.config.cache_ttl,
            },
        );
    }

    pub(super) fn insert_port_block_cache(
        &mut self,
        key: (Ipv4Addr, u16),
        job_id: JobId,
        now: Instant,
    ) {
        let cap = self.max_cache_entries();
        if !self.port_block_cache.contains_key(&key) && self.port_block_cache.len() >= cap {
            self.port_block_cache.retain(|_, v| v.expires_at > now);
            if self.port_block_cache.len() >= cap
                && let Some(&evict_key) = self
                    .port_block_cache
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k)
            {
                self.port_block_cache.remove(&evict_key);
            }
        }
        self.port_block_cache.insert(
            key,
            CachedBinding {
                value: job_id,
                expires_at: now + self.config.cache_ttl,
            },
        );
    }

    /// Apply a `SandboxLocation` update respecting monotonic `PlacementEpoch` fencing
    /// and active region blackout fencing.
    ///
    /// Returns `true` if applied or refreshed, `false` if rejected as stale or blacked out.
    pub fn update_location_cache(&mut self, loc: SandboxLocation, now: Instant) -> bool {
        if self.region_health.is_blacked_out(loc.region_id) {
            self.metrics.stale_epochs_rejected += 1;
            return false;
        }
        if let Some(&highest) = self.highest_seen_epoch.get(&loc.job_id) {
            if loc.epoch < highest {
                self.metrics.stale_epochs_rejected += 1;
                return false;
            }
            if loc.epoch == highest
                && let Some(existing) = self.location_cache.get(&loc.job_id)
                && existing.location.worker_id != loc.worker_id
            {
                self.metrics.stale_epochs_rejected += 1;
                return false;
            }
        }

        if let Some(old) = self.location_cache.remove(&loc.job_id)
            && let Some(set) = self.worker_index.get_mut(&old.location.worker_id)
        {
            set.remove(&loc.job_id);
            if set.is_empty() {
                self.worker_index.remove(&old.location.worker_id);
            }
        }

        let cap = self.max_cache_entries();
        if self.location_cache.len() >= cap {
            let expired: Vec<(JobId, WorkerId)> = self
                .location_cache
                .iter()
                .filter(|(_, v)| v.expires_at <= now)
                .map(|(&jid, v)| (jid, v.location.worker_id))
                .collect();
            for (jid, wid) in expired {
                self.remove_location_entry(jid, wid);
            }
            if self.location_cache.len() >= cap
                && let Some((evict_jid, evict_wid)) = self
                    .location_cache
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(&k, v)| (k, v.location.worker_id))
            {
                self.remove_location_entry(evict_jid, evict_wid);
            }
        }

        if !self.highest_seen_epoch.contains_key(&loc.job_id)
            && self.highest_seen_epoch.len() >= cap
        {
            self.highest_seen_epoch
                .retain(|jid, _| self.location_cache.contains_key(jid));
            if self.highest_seen_epoch.len() >= cap
                && let Some(&evict_jid) = self.highest_seen_epoch.keys().next()
            {
                self.highest_seen_epoch.remove(&evict_jid);
            }
        }

        self.highest_seen_epoch.insert(loc.job_id, loc.epoch);
        self.worker_index
            .entry(loc.worker_id)
            .or_default()
            .insert(loc.job_id);
        self.location_cache.insert(
            loc.job_id,
            CachedLocation {
                location: loc,
                expires_at: now + self.config.cache_ttl,
            },
        );
        true
    }

    /// Immediately evict every cached sandbox entry pointing to a departed worker.
    ///
    /// Highest seen placement epochs are preserved so stale lookup replicas can never
    /// repopulate the departed worker's old epoch.
    pub fn on_worker_departed(&mut self, worker_id: WorkerId) -> usize {
        let Some(sandboxes) = self.worker_index.remove(&worker_id) else {
            return 0;
        };
        let count = sandboxes.len();
        for sid in sandboxes {
            self.location_cache.remove(&sid);
        }
        self.metrics.worker_departure_evictions += count as u64;
        count
    }

    /// Evict a cached egress port block binding (e.g., on release notification).
    pub fn evict_port_block_cache(&mut self, ip: Ipv4Addr, port: u16) {
        if let Some(block_idx) = self.port_to_block_index(port) {
            self.port_block_cache.remove(&(ip, block_idx));
        }
    }

    /// Route an inbound raw IPv4/IPv6 packet from the internet.
    pub fn route_internet_packet(&mut self, raw_packet: &[u8], now: Instant) -> RouteAction {
        let mut frame = Vec::new();
        match self.route_internet_packet_fast(raw_packet, now, &mut frame) {
            FastRouteOutcome::ForwardToWorker {
                worker_id,
                worker_addr,
                job_id,
                epoch,
            } => RouteAction::ForwardToWorker {
                worker_id,
                worker_addr,
                job_id,
                epoch,
                frame,
            },
            FastRouteOutcome::HairpinToRegion {
                target_region_id,
                peer_edge_addr,
                job_id,
                epoch,
            } => RouteAction::HairpinToRegion {
                target_region_id,
                peer_edge_addr,
                job_id,
                epoch,
                frame,
            },
            FastRouteOutcome::Held(key) => RouteAction::Held { key },
            FastRouteOutcome::Dropped(reason) => RouteAction::Dropped(reason),
        }
    }

    /// Route an authenticated edge control-endpoint IPv6 packet destined to a sandbox's
    /// dedicated `/48` control prefix (`fd00:7276:0001::/48`) into a canonical
    /// `CONTROL_ENDPOINT` UDP tunnel datagram.
    pub fn route_control_packet(
        &mut self,
        job_id: JobId,
        raw_control_packet: &[u8],
        now: Instant,
    ) -> RouteAction {
        let Ok(ParsedPacket::Ipv6 { dst_ip, .. }) = parse_ip_packet(raw_control_packet) else {
            return RouteAction::Dropped(DropReason::InvalidControlAddress);
        };
        if extract_sandbox_from_control_ipv6(self.config.control_prefix_48, dst_ip) != Some(job_id)
        {
            return RouteAction::Dropped(DropReason::InvalidControlAddress);
        }
        let mut frame = Vec::new();
        match self.forward_to_sandbox_fast(
            job_id,
            raw_control_packet,
            TunnelFlags::CONTROL_ENDPOINT,
            now,
            &mut frame,
        ) {
            FastRouteOutcome::ForwardToWorker {
                worker_id,
                worker_addr,
                job_id,
                epoch,
            } => RouteAction::ForwardToWorker {
                worker_id,
                worker_addr,
                job_id,
                epoch,
                frame,
            },
            FastRouteOutcome::HairpinToRegion {
                target_region_id,
                peer_edge_addr,
                job_id,
                epoch,
            } => RouteAction::HairpinToRegion {
                target_region_id,
                peer_edge_addr,
                job_id,
                epoch,
                frame,
            },
            FastRouteOutcome::Held(key) => RouteAction::Held { key },
            FastRouteOutcome::Dropped(reason) => RouteAction::Dropped(reason),
        }
    }

    /// Zero-allocation TUN-side routing for edge-initiated connections to sandboxes.
    ///
    /// Returns `Some(outcome)` when `config.edge_ingress_addr` is configured and `raw_packet`
    /// is an IPv6 packet destined to `config.data_prefix_48`: forwards with
    /// [`TunnelFlags::EDGE_INGRESS`] if `src_ip == edge_ingress_addr`, or drops with
    /// [`DropReason::InvalidEdgeIngressSource`] otherwise. Returns `None` for all other packets
    /// (or when `edge_ingress_addr` is `None`) so the caller falls through to
    /// [`Self::route_internet_packet_fast`] unchanged.
    pub fn route_edge_ingress_packet_fast(
        &mut self,
        raw_packet: &[u8],
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> Option<FastRouteOutcome> {
        let ingress_addr = self.config.edge_ingress_addr?;
        if ingress_addr.octets()[..6] != self.config.edge_ingress_prefix_48 {
            return None;
        }
        if raw_packet.len() < 40
            || (raw_packet[0] >> 4) != 6
            || raw_packet[24..30] != self.config.data_prefix_48
        {
            return None;
        }
        let Ok(ParsedPacket::Ipv6 { src_ip, dst_ip, .. }) = parse_ip_packet(raw_packet) else {
            return None;
        };
        let job_id = extract_job_id_from_ipv6(self.config.data_prefix_48, dst_ip)?;
        if src_ip != ingress_addr {
            self.metrics.edge_ingress_source_drops += 1;
            return Some(FastRouteOutcome::Dropped(
                DropReason::InvalidEdgeIngressSource,
            ));
        }
        let outcome = self.forward_to_sandbox_fast(
            job_id,
            raw_packet,
            TunnelFlags::EDGE_INGRESS,
            now,
            out_frame,
        );
        if matches!(outcome, FastRouteOutcome::ForwardToWorker { .. }) {
            self.metrics.edge_ingress_routed += 1;
        }
        Some(outcome)
    }

    /// Zero-allocation hot path for routing an inbound internet packet into a reusable `out_frame` buffer.
    pub fn route_internet_packet_fast(
        &mut self,
        raw_packet: &[u8],
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> FastRouteOutcome {
        let parsed = match parse_ip_packet(raw_packet) {
            Ok(p) => p,
            Err(_) => {
                self.metrics.malformed_packets_dropped += 1;
                return FastRouteOutcome::Dropped(DropReason::MalformedPacket);
            }
        };

        match parsed {
            ParsedPacket::Ipv4 {
                dst_ip, transport, ..
            } if self.config.shared_egress_ips.contains(&dst_ip) => {
                self.route_shared_egress_ipv4(raw_packet, dst_ip, transport, now, out_frame)
            }
            ParsedPacket::Ipv4 {
                dst_ip,
                is_fragmented,
                transport,
                ..
            } => {
                let is_icmp_err = matches!(transport, Ipv4TransportInfo::IcmpError { .. });
                self.route_dedicated_ip(
                    raw_packet,
                    IpAddr::V4(dst_ip),
                    is_fragmented,
                    is_icmp_err,
                    now,
                    out_frame,
                )
            }
            ParsedPacket::Ipv6 {
                dst_ip,
                is_fragmented,
                ..
            } => self.route_dedicated_ip(
                raw_packet,
                IpAddr::V6(dst_ip),
                is_fragmented,
                false,
                now,
                out_frame,
            ),
        }
    }

    fn route_shared_egress_ipv4(
        &mut self,
        raw_packet: &[u8],
        dst_ip: Ipv4Addr,
        transport: Ipv4TransportInfo,
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> FastRouteOutcome {
        let (lookup_port, is_icmp_error) = match transport {
            Ipv4TransportInfo::NonFirstFragment { .. } => {
                self.metrics.non_first_fragments_dropped += 1;
                return FastRouteOutcome::Dropped(DropReason::NonFirstFragmentOnSharedEgressIp);
            }
            Ipv4TransportInfo::Ports { dst_port, .. } => (dst_port, false),
            Ipv4TransportInfo::IcmpEcho { id, .. } => (id, false),
            Ipv4TransportInfo::IcmpError {
                inner_src_ip,
                inner_source_port_or_id,
                ..
            } => {
                if inner_src_ip != dst_ip {
                    return FastRouteOutcome::Dropped(DropReason::IcmpQuotedSourceMismatch);
                }
                (inner_source_port_or_id, true)
            }
            Ipv4TransportInfo::Other { .. } => {
                return FastRouteOutcome::Dropped(DropReason::UnsupportedSharedEgressTransport);
            }
        };

        let Some(block_index) = self.port_to_block_index(lookup_port) else {
            return FastRouteOutcome::Dropped(DropReason::PortBlockNotFound);
        };

        let job_id = match self.resolve_port_block_cached(dst_ip, block_index, lookup_port, now) {
            LookupResult::Found(sid) => sid,
            LookupResult::NotFound => {
                return FastRouteOutcome::Dropped(DropReason::PortBlockNotFound);
            }
            LookupResult::Pending => {
                let key = HoldKey::PortBlock {
                    ip: dst_ip,
                    block_index,
                };
                return self.hold_packet(
                    key,
                    HeldPacket {
                        raw_packet: raw_packet.to_vec(),
                        received_at: now,
                        flags: TunnelFlags::EGRESS_RETURN,
                        pre_resolved_sandbox: None,
                    },
                );
            }
        };

        let outcome = self.forward_to_sandbox_fast(
            job_id,
            raw_packet,
            TunnelFlags::EGRESS_RETURN,
            now,
            out_frame,
        );
        if matches!(
            outcome,
            FastRouteOutcome::ForwardToWorker { .. } | FastRouteOutcome::HairpinToRegion { .. }
        ) {
            if is_icmp_error {
                self.metrics.icmp_errors_routed += 1;
            } else {
                self.metrics.egress_returns_routed += 1;
            }
        }
        outcome
    }

    fn route_dedicated_ip(
        &mut self,
        raw_packet: &[u8],
        dst_ip: IpAddr,
        is_fragmented: bool,
        is_icmp_error: bool,
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> FastRouteOutcome {
        let job_id = match self.resolve_dedicated_ip_cached(dst_ip, now) {
            LookupResult::Found(sid) => sid,
            LookupResult::NotFound => {
                return FastRouteOutcome::Dropped(DropReason::DedicatedIpNotFound);
            }
            LookupResult::Pending => {
                let key = HoldKey::DedicatedIp(dst_ip);
                return self.hold_packet(
                    key,
                    HeldPacket {
                        raw_packet: raw_packet.to_vec(),
                        received_at: now,
                        flags: TunnelFlags::DEDICATED_INGRESS,
                        pre_resolved_sandbox: None,
                    },
                );
            }
        };

        let outcome = self.forward_to_sandbox_fast(
            job_id,
            raw_packet,
            TunnelFlags::DEDICATED_INGRESS,
            now,
            out_frame,
        );
        if matches!(
            outcome,
            FastRouteOutcome::ForwardToWorker { .. } | FastRouteOutcome::HairpinToRegion { .. }
        ) {
            self.metrics.dedicated_ingress_routed += 1;
            if is_fragmented {
                self.metrics.dedicated_fragments_forwarded += 1;
            }
            if is_icmp_error {
                self.metrics.icmp_errors_routed += 1;
            }
        }
        outcome
    }

    pub(super) fn forward_to_sandbox_fast(
        &mut self,
        job_id: JobId,
        raw_packet: &[u8],
        flags: TunnelFlags,
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> FastRouteOutcome {
        let loc = match self.resolve_location_cached(job_id, now) {
            LookupResult::Found(l) => l,
            LookupResult::NotFound => {
                return FastRouteOutcome::Dropped(DropReason::LocationNotFound);
            }
            LookupResult::Pending => {
                let key = HoldKey::SandboxLocation(job_id);
                return self.hold_packet(
                    key,
                    HeldPacket {
                        raw_packet: raw_packet.to_vec(),
                        received_at: now,
                        flags,
                        pre_resolved_sandbox: Some(job_id),
                    },
                );
            }
        };

        if loc.region_id == self.config.local_region_id {
            let hdr = TunnelHeader::data(
                loc.job_id,
                loc.network_id,
                loc.epoch,
                self.config.local_region_id,
                loc.region_id,
                flags,
                raw_packet.len() as u32,
            );
            if encode_intra_region_frame_into(
                &hdr,
                raw_packet,
                self.config.intra_region_key.as_ref(),
                out_frame,
            )
            .is_err()
            {
                return FastRouteOutcome::Dropped(DropReason::InvalidTunnelFrame);
            }
            FastRouteOutcome::ForwardToWorker {
                worker_id: loc.worker_id,
                worker_addr: loc.worker_addr,
                job_id: loc.job_id,
                epoch: loc.epoch,
            }
        } else {
            if flags.contains(TunnelFlags::EDGE_INGRESS) {
                self.metrics.edge_ingress_remote_region_drops += 1;
                return FastRouteOutcome::Dropped(DropReason::EdgeIngressRemoteRegion);
            }
            if self.region_health.is_blacked_out(loc.region_id) {
                self.metrics.blackout_relay_drops += 1;
                self.blackout_counters.inc_relay_drops();
                return FastRouteOutcome::Dropped(DropReason::RegionBlackedOut);
            }
            // L10 cross-region hairpin relay: authenticate & encrypt with ChaCha20-Poly1305.
            let Some(peer_state) = self.region_peers.get_mut(&loc.region_id) else {
                return FastRouteOutcome::Dropped(DropReason::UnknownRemoteRegion);
            };
            let prefix = peer_state.next_tx_prefix(self.config.local_region_id);
            let hdr = TunnelHeader::data(
                loc.job_id,
                loc.network_id,
                loc.epoch,
                self.config.local_region_id,
                loc.region_id,
                flags.union(TunnelFlags::HAIRPIN_RETURN),
                0,
            );
            match seal_hairpin_frame(&hdr, &peer_state.tx.subkey, prefix, raw_packet) {
                Ok(sealed) => {
                    *out_frame = sealed;
                    self.metrics.hairpin_return_sent += 1;
                    FastRouteOutcome::HairpinToRegion {
                        target_region_id: loc.region_id,
                        peer_edge_addr: peer_state.peer.peer_edge_addr,
                        job_id: loc.job_id,
                        epoch: loc.epoch,
                    }
                }
                Err(_) => FastRouteOutcome::Dropped(DropReason::InvalidTunnelFrame),
            }
        }
    }

    pub(super) fn port_to_block_index(&self, port: u16) -> Option<u16> {
        if self.config.port_block_size == 0 || port < self.config.port_block_start {
            return None;
        }
        Some((port - self.config.port_block_start) / self.config.port_block_size)
    }

    fn resolve_dedicated_ip_cached(&mut self, ip: IpAddr, now: Instant) -> LookupResult<JobId> {
        if let Some(entry) = self.dedicated_cache.get(&ip)
            && entry.expires_at > now
        {
            self.metrics.cache_hits += 1;
            return LookupResult::Found(entry.value);
        }
        self.metrics.cache_misses += 1;
        match self.dedicated_lookup.lookup_dedicated_ip(ip) {
            LookupResult::Found(sid) => {
                self.insert_dedicated_cache(ip, sid, now);
                LookupResult::Found(sid)
            }
            other => other,
        }
    }

    fn resolve_port_block_cached(
        &mut self,
        ip: Ipv4Addr,
        block_index: u16,
        port: u16,
        now: Instant,
    ) -> LookupResult<JobId> {
        if let Some(entry) = self.port_block_cache.get(&(ip, block_index))
            && entry.expires_at > now
        {
            self.metrics.cache_hits += 1;
            return LookupResult::Found(entry.value);
        }
        self.metrics.cache_misses += 1;
        match self.port_block_lookup.lookup_port_block(ip, port) {
            LookupResult::Found(sid) => {
                self.insert_port_block_cache((ip, block_index), sid, now);
                LookupResult::Found(sid)
            }
            other => other,
        }
    }

    pub(super) fn resolve_location_cached(
        &mut self,
        job_id: JobId,
        now: Instant,
    ) -> LookupResult<SandboxLocation> {
        if let Some(entry) = self.location_cache.get(&job_id)
            && entry.expires_at > now
        {
            self.metrics.cache_hits += 1;
            return LookupResult::Found(entry.location.clone());
        }
        self.metrics.cache_misses += 1;
        match self.location_lookup.lookup_location(job_id) {
            LookupResult::Found(loc) => {
                if self.update_location_cache(loc.clone(), now) {
                    LookupResult::Found(loc)
                } else if let Some(cached) = self.location_cache.get(&job_id) {
                    LookupResult::Found(cached.location.clone())
                } else {
                    LookupResult::NotFound
                }
            }
            other => other,
        }
    }
}
