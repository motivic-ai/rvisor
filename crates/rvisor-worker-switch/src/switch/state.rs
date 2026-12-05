use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use mio::Token;
use rvisor_protocol::{JobId, PlacementEpoch, ProjectId, WorkerId};

use crate::dns::TcpDnsTable;
use crate::egress_throttle::EgressBandwidthBucket;
use crate::gso::GroTable;
use crate::hold::{HeldItem, HoldKey, HoldQueue};
use crate::location::{LocationCache, MeshNames, MeshSet};
use crate::nic::{NicFrame, NicPort};
use crate::policy::{DedicatedIngressIp, EgressBlock, SandboxPolicyEngine};
use crate::ratelimit::SandboxRateLimiter;
use crate::tunnel::{MAX_GSO_BYTES, MAX_GSO_SEGMENTS, TunnelReplayTable};

use super::activity::SandboxActivityCounters;
use super::{Switch, SwitchStats};

// ============================================================================
// Internal Switch State
// ============================================================================

#[derive(PartialEq)]
pub(super) enum EdgeSender {
    ListedEdge,
    MigrationSource,
}

pub(super) struct LocalSandbox {
    /// Authorized previous worker and exclusive deadline on this switch's clock.
    pub(super) migration_source: Option<(SocketAddr, u64)>,
    pub(super) job_id: JobId,
    /// Monotonic per-switch registration generation, assigned on every `insert_sandbox` so
    /// held frames from an earlier registration are never delivered to a re-registered job.
    pub(super) registration_gen: u64,
    pub(super) tenant_id: ProjectId,
    pub(super) environment_id: u32,
    pub(super) network_id: u64,
    pub(super) mesh_ids: MeshSet,
    pub(super) mesh_names: MeshNames,
    pub(super) epoch: PlacementEpoch,
    pub(super) ipv6: Ipv6Addr,
    pub(super) lease_deadline_ms: u64,
    /// Whether the attached [`EgressUplink`] has already been told this sandbox's lease expired.
    pub(super) lease_expired_notified: bool,
    pub(super) egress_blocks: Vec<EgressBlock>,
    pub(super) dedicated_ingress_ips: Vec<DedicatedIngressIp>,
    pub(super) policy_engine: SandboxPolicyEngine,
    pub(super) tx_limiter: SandboxRateLimiter,
    pub(super) rx_limiter: SandboxRateLimiter,
    pub(super) egress_bandwidth: Arc<EgressBandwidthBucket>,
    pub(super) gro: GroTable,
    pub(super) tcp_dns: TcpDnsTable,
    pub(super) activity: Arc<SandboxActivityCounters>,
    pub(super) nic: Arc<dyn NicPort>,
    /// Event-loop token of `nic`'s TX wake fd; `None` when the port has no fd and is polled.
    pub(super) token: Option<Token>,
    /// Queued on [`Switch::run`]'s ready list.
    pub(super) scheduled: bool,
}

pub(super) struct MovingOutEntry {
    /// Previous worker and its original attach deadline if this job moved twice.
    pub(super) migration_source: Option<(SocketAddr, u64)>,
    pub(super) tenant_id: ProjectId,
    pub(super) environment_id: u32,
    pub(super) network_id: u64,
    pub(super) mesh_ids: MeshSet,
    pub(super) target_worker_id: WorkerId,
    pub(super) target_addr: SocketAddr,
    pub(super) target_region_id: u16,
    pub(super) new_epoch: PlacementEpoch,
    pub(super) grace_until_ms: u64,
}

pub(super) struct PendingMoveIn {
    pub(super) expected_epoch: PlacementEpoch,
    pub(super) environment_id: u32,
    pub(super) network_id: u64,
    pub(super) mesh_ids: MeshSet,
    pub(super) mesh_names: MeshNames,
    pub(super) authorized_source: Option<SocketAddr>,
    pub(super) buffered: VecDeque<NicFrame>,
    pub(super) cap: usize,
}

/// Maximum edge-ingress peer mappings remembered by a switch (one per edge, not per connection).
pub const MAX_EDGE_INGRESS_PEERS: usize = 64;

#[derive(Default)]
pub(super) struct EdgeIngressPeers {
    pub(super) entries: HashMap<Ipv6Addr, (SocketAddr, u64)>,
    pub(super) seq: u64,
}

impl EdgeIngressPeers {
    pub(super) fn record(&mut self, edge_ip: Ipv6Addr, peer_addr: SocketAddr) {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        if let Some(entry) = self.entries.get_mut(&edge_ip) {
            *entry = (peer_addr, seq);
            return;
        }
        if self.entries.len() >= MAX_EDGE_INGRESS_PEERS
            && let Some(&oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, s))| *s)
                .map(|(ip, _)| ip)
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(edge_ip, (peer_addr, seq));
    }

    pub(super) fn get(&self, edge_ip: Ipv6Addr) -> Option<SocketAddr> {
        self.entries.get(&edge_ip).map(|&(addr, _)| addr)
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Sentinel stored in [`Switch::earliest_hold_deadline_ms`] when `hold_queue` is empty.
pub(super) const NO_HOLD_DEADLINE_MS: u64 = u64::MAX;

/// Maximum hold deadline assigned to an item so it can never equal [`NO_HOLD_DEADLINE_MS`].
pub(super) const MAX_HOLD_DEADLINE_MS: u64 = u64::MAX - 1;

/// Minimum bound on the number of distinct wait keys buffered in [`SettledWaiters`].
pub(super) const MIN_SETTLED_LOCATIONS_CAP: usize = 1024;

/// Bounded set of wait keys (location job IDs or `(network_id, alias)` pairs) whose background
/// fetch settled since the dataplane last drained it.
///
/// Holds at most `max(location_hold_frames_total, 1024)` keys. When an insert would exceed that
/// cap, `overflowed` is set instead and further inserts are skipped until the next drain. When
/// `process_location_holds` sees `overflowed`, it treats every key that currently has held
/// items in `HoldQueue` as settled for that pass (at most `location_hold_frames_total` of them),
/// then clears both `overflowed` and `keys`. This is correct because a settle notification only
/// tells the dataplane to look again, and looking again at a key that has not settled simply holds
/// the item again under its original deadline.
#[derive(Default)]
pub(super) struct SettledWaiters {
    pub(super) keys: HashSet<HoldKey>,
    pub(super) overflowed: bool,
}

/// RAII guard owning a checked-out [`HoldQueue`] slot index across off-lock release work.
///
/// Normal paths disarm this guard under `self.state` via [`Self::finish`] or [`Self::rehold`].
/// If a trait callback (`LocationLookup`, `AliasDirectory`, `UpstreamResolver`) panics while an
/// item is checked out, `Drop` acquires `self.state` (tolerating mutex poison), finishes the item
/// as dropped, counts it in [`SwitchStats::location_hold_unregister_drops`], and re-syncs
/// [`Switch::earliest_hold_deadline_ms`] so later items still expire and [`Switch::run`] cannot
/// spin on a wedged FIFO head.
pub(super) struct CheckedOutHoldGuard<'a> {
    pub(super) switch: &'a Switch,
    pub(super) idx: Option<usize>,
}

impl<'a> CheckedOutHoldGuard<'a> {
    pub(super) fn new(switch: &'a Switch, idx: usize) -> Self {
        Self {
            switch,
            idx: Some(idx),
        }
    }

    pub(super) fn finish(mut self, st: &mut SwitchState) {
        if let Some(idx) = self.idx.take() {
            st.hold_queue.finish_checked_out(idx);
            self.switch.sync_earliest_hold_deadline(st);
        }
    }

    pub(super) fn rehold(mut self, st: &mut SwitchState, item: HeldItem, prepend_dst: bool) {
        if let Some(idx) = self.idx.take() {
            st.hold_queue.rehold_checked_out(idx, item, prepend_dst);
            self.switch.sync_earliest_hold_deadline(st);
        }
    }
}

impl Drop for CheckedOutHoldGuard<'_> {
    fn drop(&mut self) {
        if let Some(idx) = self.idx.take() {
            let mut st = self.switch.state.lock().unwrap_or_else(|e| e.into_inner());
            st.hold_queue.finish_checked_out(idx);
            st.stats.location_hold_unregister_drops += 1;
            self.switch.sync_earliest_hold_deadline(&st);
        }
    }
}

pub(super) enum HeldUdpDns<'a> {
    /// Settled before deadline; slot owned by `guard` remains pinned in `hold_queue`'s FIFO until
    /// finalized or re-held.
    Settled {
        guard: CheckedOutHoldGuard<'a>,
        waiting_on: HoldKey,
        deadline_ms: u64,
    },
    /// Popped from `hold_queue` at its deadline; re-processed once with `Pending` treated as
    /// `Absent` to emit the late negative answer.
    Expired,
}

pub(super) struct SwitchState {
    pub(super) sandboxes: HashMap<JobId, LocalSandbox>,
    pub(super) next_registration_gen: u64,
    pub(super) moving_out: HashMap<JobId, MovingOutEntry>,
    pub(super) pending_move_in: HashMap<JobId, PendingMoveIn>,
    pub(super) location_cache: LocationCache,
    pub(super) hold_queue: HoldQueue,
    pub(super) edge_ingress_peers: EdgeIngressPeers,
    pub(super) replay_table: TunnelReplayTable,
    pub(super) stats: SwitchStats,
    pub(super) next_token: usize,
    pub(super) tokens: HashMap<Token, JobId>,
    /// Sandboxes registered since the event loop last looked; their TX rings are not armed yet.
    pub(super) kicked: HashSet<JobId>,
    /// Sandboxes whose port has no wake fd, served on every loop pass.
    pub(super) polled: HashSet<JobId>,
}

pub(super) const WAKER_TOKEN: Token = Token(0);
pub(super) const TUNNEL_TOKEN: Token = Token(1);
pub(super) const FIRST_SANDBOX_TOKEN: usize = 2;

/// Tunnel datagrams queued for one [`TunnelTransport::send_segments`]: consecutive datagrams
/// to `dst`, each `seg` bytes except a shorter last one, which closes the run.
#[derive(Default)]
pub(super) struct TunnelTxRun {
    pub(super) dst: Option<SocketAddr>,
    pub(super) seg: usize,
    pub(super) count: usize,
    pub(super) closed: bool,
    pub(super) buf: Vec<u8>,
}

impl TunnelTxRun {
    pub(super) fn fits(&self, dst: SocketAddr, len: usize) -> bool {
        self.dst == Some(dst)
            && !self.closed
            && len <= self.seg
            && self.count < MAX_GSO_SEGMENTS
            && self.buf.len() + len <= MAX_GSO_BYTES
    }

    pub(super) fn push(&mut self, dst: SocketAddr, datagram: &[u8]) {
        if self.count == 0 {
            self.dst = Some(dst);
            self.seg = datagram.len();
        } else if datagram.len() < self.seg {
            self.closed = true;
        }
        self.buf.extend_from_slice(datagram);
        self.count += 1;
    }
}

/// Idle wait of [`Switch::run`] while any port or the transport has no wake fd.
pub(super) const POLLED_PORT_INTERVAL: Duration = Duration::from_millis(1);

pub(super) fn schedule(st: &mut SwitchState, id: JobId, ready: &mut Vec<JobId>) {
    if let Some(sb) = st.sandboxes.get_mut(&id)
        && !sb.scheduled
    {
        sb.scheduled = true;
        ready.push(id);
    }
}

/// Dequeue up to `max` TX frames from `sb`, dropping them if its lease has expired.
pub(super) fn dequeue_tx(
    sb: &LocalSandbox,
    max: usize,
    now: u64,
    fenced: &mut u64,
    out: &mut Vec<(JobId, Vec<NicFrame>)>,
) -> usize {
    let mut batch = Vec::new();
    let n = sb.nic.tx_dequeue_batch(&mut batch, max);
    if n == 0 {
        return 0;
    }
    if now >= sb.lease_deadline_ms {
        *fenced += n as u64;
    } else {
        out.push((sb.job_id, batch));
    }
    n
}
