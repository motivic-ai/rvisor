//! Core per-machine virtual switch (`Switch`): worker-authoritative registration,
//! same-worker GSO-preserving fast path, cross-worker & inter-region UDP tunnels
//! with inner GSO/GRO, tenant isolation, control-endpoint prefix isolation,
//! egress source validation & policy, DNS proxy, token-bucket rate limiting,
//! inline monotonic lease fencing, and L4 live-migration cutover.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Registry, Token, Waker};
use rvisor_protocol::{JobId, WorkerId};

use crate::address::AddressConfig;
use crate::dns::{AliasDirectory, UpstreamResolver};
use crate::hold::{HeldItem, HeldPayload, HoldKey, HoldLimits, HoldQueue};
use crate::location::{LocationCache, LocationEntry, LocationLookup};
use crate::nic::NicFrame;
use crate::policy::EgressBlock;
use crate::tunnel::{NonceGenerator, TunnelReplayTable, TunnelTransport};

mod activity;
mod clock;
mod config;
mod lifecycle;
mod migration;
mod rollback;
mod rx;
mod state;
mod tx;
mod tx_dns;
mod upgrade_hooks;

#[cfg(test)]
mod tests;

pub use activity::{SandboxActivity, SandboxActivityHandle};
pub use clock::{ManualClock, MonotonicClock, SystemMonotonicClock};
pub use config::{
    CaptureEgressSink, DEFAULT_LOCATION_HOLD_BYTES_PER_SANDBOX, DEFAULT_LOCATION_HOLD_BYTES_TOTAL,
    DEFAULT_LOCATION_HOLD_FRAMES_PER_SANDBOX, DEFAULT_LOCATION_HOLD_FRAMES_TOTAL,
    DEFAULT_LOCATION_HOLD_MS, EgressPacket, EgressRefusal, EgressReturn, EgressSink, EgressUplink,
    ImportedSandboxState, MoveInSummary, MoveOutSummary, ReturnError, SandboxRegistration,
    SwitchConfig, SwitchError, SwitchStats,
};
pub use rollback::{SandboxRollbackOptions, SandboxRollbackReport};
pub use state::MAX_EDGE_INGRESS_PEERS;

use state::{
    CheckedOutHoldGuard, EdgeIngressPeers, FIRST_SANDBOX_TOKEN, HeldUdpDns,
    MIN_SETTLED_LOCATIONS_CAP, NO_HOLD_DEADLINE_MS, POLLED_PORT_INTERVAL, SettledWaiters,
    SwitchState, TUNNEL_TOKEN, TunnelTxRun, WAKER_TOKEN, schedule,
};

// ============================================================================
// Switch Public Engine
// ============================================================================

/// Per-machine virtual switch daemon/library (`rvisor-worker-switch`).
pub struct Switch {
    config: SwitchConfig,
    transport: Arc<dyn TunnelTransport>,
    locations: Arc<dyn LocationLookup>,
    aliases: Arc<dyn AliasDirectory>,
    upstream_dns: Arc<dyn UpstreamResolver>,
    clock: Arc<dyn MonotonicClock>,
    egress_sink: Option<Arc<dyn EgressSink>>,
    egress_uplink: OnceLock<Arc<dyn EgressUplink>>,
    nonce_gen: NonceGenerator,
    state: Mutex<SwitchState>,
    /// Wait keys (location job IDs or `(network_id, alias)` pairs) whose background fetch settled
    /// since the dataplane last drained them. Guarded by its own leaf mutex so
    /// [`Switch::on_location_settled`] and [`Switch::on_alias_settled`] never block on the
    /// dataplane's `state` lock. Bounded to `max(location_hold_frames_total, 1024)` keys with an
    /// overflow fallback; replaced with an empty set (`std::mem::take`) on every drain.
    settled_waiters: Mutex<SettledWaiters>,
    /// Set by [`Switch::on_location_settled`] / [`Switch::on_alias_settled`] under
    /// `settled_waiters` and cleared under `settled_waiters` on drain (or retirement) so
    /// [`Switch::process_location_holds`] skips locking `settled_waiters` and reading the clock
    /// when nothing is held and no settle was recorded.
    has_settled_waiters: AtomicBool,
    /// Earliest hold deadline currently in `state.hold_queue` (`NO_HOLD_DEADLINE_MS` when empty),
    /// kept in sync under `state` so [`Switch::run`] and [`Switch::process_location_holds`] see
    /// an empty hold queue with an atomic load and zero lock acquisitions.
    earliest_hold_deadline_ms: AtomicU64,
    poll: Mutex<Poll>,
    registry: Registry,
    waker: Waker,
    stop: AtomicBool,
    tunnel_polled: bool,
    tunnel_tx: Mutex<TunnelTxRun>,
    tunnel_rx_buf: Mutex<Vec<u8>>,
}

impl Switch {
    /// Construct a new [`Switch`] wired to the given tunnel transport, location lookup,
    /// alias directory, upstream DNS resolver, and monotonic clock.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: SwitchConfig,
        transport: Arc<dyn TunnelTransport>,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
    ) -> Result<Self, SwitchError> {
        config
            .address_config
            .validate()
            .map_err(SwitchError::InvalidConfig)?;
        config.validate_tunnel_addr(transport.local_addr())?;
        let ttl = config.location_cache_ttl_ms;
        let hold_limits = HoldLimits {
            hold_ms: config.location_hold_ms,
            max_frames_per_sandbox: config.location_hold_frames_per_sandbox,
            max_bytes_per_sandbox: config.location_hold_bytes_per_sandbox,
            max_frames_total: config.location_hold_frames_total,
            max_bytes_total: config.location_hold_bytes_total,
        };
        let nonce_gen = NonceGenerator::new();
        let poll = Poll::new().map_err(SwitchError::Io)?;
        let registry = poll.registry().try_clone().map_err(SwitchError::Io)?;
        let waker = Waker::new(&registry, WAKER_TOKEN).map_err(SwitchError::Io)?;
        let tunnel_fd = transport.recv_fd();
        if let Some(fd) = tunnel_fd {
            registry
                .register(&mut SourceFd(&fd), TUNNEL_TOKEN, Interest::READABLE)
                .map_err(SwitchError::Io)?;
        }
        Ok(Self {
            config,
            transport,
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            egress_uplink: OnceLock::new(),
            nonce_gen,
            state: Mutex::new(SwitchState {
                sandboxes: HashMap::new(),
                next_registration_gen: 0,
                moving_out: HashMap::new(),
                pending_move_in: HashMap::new(),
                location_cache: LocationCache::new(ttl),
                hold_queue: HoldQueue::new(hold_limits),
                edge_ingress_peers: EdgeIngressPeers::default(),
                replay_table: TunnelReplayTable::new(),
                stats: SwitchStats::default(),
                next_token: FIRST_SANDBOX_TOKEN,
                tokens: HashMap::new(),
                kicked: HashSet::new(),
                polled: HashSet::new(),
            }),
            settled_waiters: Mutex::new(SettledWaiters::default()),
            has_settled_waiters: AtomicBool::new(false),
            earliest_hold_deadline_ms: AtomicU64::new(NO_HOLD_DEADLINE_MS),
            poll: Mutex::new(poll),
            registry,
            waker,
            stop: AtomicBool::new(false),
            tunnel_polled: tunnel_fd.is_none(),
            tunnel_tx: Mutex::new(TunnelTxRun::default()),
            tunnel_rx_buf: Mutex::new(vec![0u8; 65_536]),
        })
    }

    /// Send internet-bound packets to `uplink` from now on, instead of tunnelling them to an
    /// edge. Set once, before sandboxes send.
    pub fn set_egress_uplink(&self, uplink: Arc<dyn EgressUplink>) -> Result<(), SwitchError> {
        self.egress_uplink
            .set(uplink)
            .map_err(|_| SwitchError::InvalidConfig("egress uplink already set"))
    }

    /// Deliver a frame an [`EgressUplink`] produced to `job_id`'s NIC, under the same lease
    /// fence and receive rate limit as tunnelled traffic. See [`EgressReturn::deliver`].
    pub fn deliver_egress_return(&self, job_id: JobId, frame: NicFrame) -> Result<(), ReturnError> {
        let now = self.clock.now_ms();
        let bytes = frame.payload.len() as u64;
        let mut st = self.state.lock().unwrap();
        let Some(sb) = st.sandboxes.get_mut(&job_id) else {
            st.stats.egress_return_drops += 1;
            return Err(ReturnError::Gone);
        };
        if now >= sb.lease_deadline_ms {
            st.stats.lease_fenced_drops += 1;
            return Err(ReturnError::Gone);
        }
        if !sb.rx_limiter.allow(bytes, 1, now) {
            st.stats.rate_limited_drops += 1;
            return Ok(());
        }
        if sb.nic.rx_enqueue_batch(std::slice::from_ref(&frame)) == 0 {
            sb.rx_limiter.refund(bytes, 1);
            return Err(ReturnError::Full(frame));
        }
        sb.activity.record_rx(now, 1);
        st.stats.egress_return_frames += 1;
        Ok(())
    }

    /// Called with the state lock held, as is [`EgressUplink::send`], so an uplink never sees a
    /// frame for a sandbox after its removal.
    fn uplink_sandbox_removed(&self, job_id: JobId) {
        if let Some(uplink) = self.egress_uplink.get() {
            uplink.sandbox_removed(job_id);
        }
    }

    /// Local bound UDP tunnel address of this switch.
    pub fn local_tunnel_addr(&self) -> SocketAddr {
        self.transport.local_addr()
    }

    /// Worker ID of this switch.
    pub const fn worker_id(&self) -> WorkerId {
        self.config.worker_id
    }

    /// Region ID of this switch.
    pub const fn region_id(&self) -> u16 {
        self.config.region_id
    }

    /// Addressing configuration of this switch.
    pub const fn address_config(&self) -> &AddressConfig {
        &self.config.address_config
    }

    /// Return a point-in-time snapshot of dataplane statistics.
    pub fn stats(&self) -> SwitchStats {
        self.state.lock().unwrap().stats
    }

    /// Number of currently registered local sandboxes.
    pub fn registered_sandbox_count(&self) -> usize {
        self.state.lock().unwrap().sandboxes.len()
    }

    /// Number of edge-ingress peer entries currently remembered (bounded by [`MAX_EDGE_INGRESS_PEERS`]).
    pub fn edge_ingress_peer_count(&self) -> usize {
        self.state.lock().unwrap().edge_ingress_peers.len()
    }

    /// Number of frames currently held in the location hold queue awaiting a pending fetch.
    pub fn held_location_frame_count(&self) -> usize {
        self.state.lock().unwrap().hold_queue.len()
    }

    /// Number of distinct wait keys (locations and aliases) currently recorded in the
    /// pending-settle set awaiting the next dataplane pass (bounded by
    /// `max(location_hold_frames_total, 1024)`).
    pub fn settled_location_count(&self) -> usize {
        self.settled_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys
            .len()
    }

    #[inline]
    fn settled_locations_cap(&self) -> usize {
        self.config
            .location_hold_frames_total
            .max(MIN_SETTLED_LOCATIONS_CAP)
    }

    fn record_settled_waiter(&self, key: HoldKey) {
        if self.stop.load(Ordering::Acquire) {
            return;
        }
        let cap = self.settled_locations_cap();
        let should_wake = {
            let mut settled = self
                .settled_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            if settled.overflowed || settled.keys.contains(&key) {
                false
            } else if settled.keys.len() >= cap {
                settled.overflowed = true;
                self.has_settled_waiters.store(true, Ordering::Release);
                true
            } else {
                settled.keys.insert(key);
                self.has_settled_waiters.store(true, Ordering::Release);
                true
            }
        };
        if should_wake {
            let _ = self.waker.wake();
        }
    }

    /// Notify the switch that a background location fetch for `job_id` has settled (present,
    /// absent, failed, or invalidated).
    ///
    /// Callable from any thread and never acquires the switch's dataplane state lock: records
    /// `job_id` under a dedicated leaf mutex and wakes [`Switch::run`] via the existing [`Waker`].
    ///
    /// Records IDs even when nothing is currently held (closing the settle-before-hold race
    /// between `lookup_or_pending` returning `Pending` and the frame entering `HoldQueue`). The
    /// set holds at most `max(location_hold_frames_total, 1024)` keys; when an insert would exceed
    /// that cap, an overflow flag is set instead and further inserts are skipped until the next
    /// drain, which then re-checks every key currently holding frames in `HoldQueue`.
    /// That fallback is sound because a settle notification only tells the dataplane to look
    /// again, and looking again at a key that has not settled simply holds the item again under
    /// its original deadline.
    ///
    /// Does nothing once [`Self::stop`] has been called or the switch has been retired by
    /// `retire_for_upgrade_commit` (both set `self.stop`).
    pub fn on_location_settled(&self, job_id: JobId) {
        self.record_settled_waiter(HoldKey::Location(job_id));
    }

    /// Notify the switch that a background alias fetch for `(network_id, alias)` has settled
    /// (present, absent, failed, or invalidated).
    ///
    /// Normalizes `alias` (strips a single trailing `.` and ASCII-lowercases); invalid or empty
    /// aliases are ignored without waking the dataplane. Callable from any thread and never
    /// acquires the switch's dataplane state lock.
    pub fn on_alias_settled(&self, network_id: u64, alias: &str) {
        let normalized = alias
            .strip_suffix('.')
            .unwrap_or(alias)
            .to_ascii_lowercase();
        if normalized.is_empty()
            || normalized.len() > 63
            || normalized.contains('.')
            || !normalized.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return;
        }
        self.record_settled_waiter(HoldKey::Alias {
            network_id,
            alias: normalized,
        });
    }

    #[inline]
    fn sync_earliest_hold_deadline(&self, st: &SwitchState) {
        self.earliest_hold_deadline_ms.store(
            st.hold_queue
                .earliest_deadline_ms()
                .unwrap_or(NO_HOLD_DEADLINE_MS),
            Ordering::Release,
        );
    }

    /// Return `(job_id, egress_blocks)` for every currently registered local sandbox,
    /// sorted deterministically by `job_id`.
    ///
    /// Used by `rvisor-worker` after a live-upgrade switch commit to reconstruct its
    /// attached-sandbox tracking and remaining egress port-block pool.
    pub fn attached_sandbox_metadata(&self) -> Vec<(JobId, Vec<EgressBlock>)> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<(JobId, Vec<EgressBlock>)> = st
            .sandboxes
            .values()
            .map(|sb| (sb.job_id, sb.egress_blocks.clone()))
            .collect();
        out.sort_by_key(|(id, _)| (id.shard, id.sequence));
        out
    }

    /// Return the currently cached location entry for `job_id`, if fresh.
    pub fn cached_location(&self, job_id: JobId) -> Option<LocationEntry> {
        let now = self.clock.now_ms();
        self.state.lock().unwrap().location_cache.get(job_id, now)
    }

    // ------------------------------------------------------------------------
    // Dataplane Poll & Forwarding Loops
    // ------------------------------------------------------------------------

    /// Poll settled/expired location holds, all registered sandboxes' TX rings, AND the inbound
    /// UDP tunnel once.
    ///
    /// # Concurrency
    ///
    /// The dataplane entry points ([`Self::run`], [`Self::poll_once`], [`Self::poll_sandbox_tx`],
    /// and [`Self::poll_tunnel_rx`]) are for **one thread at a time** ([`Self::run`] serialises
    /// its own callers, but manual `poll_*` calls are not locked against each other or against
    /// [`Self::run`]). Per-destination FIFO ordering of held frames and the settle-before-hold
    /// hand-off of settled IDs rely on a single dataplane caller.
    ///
    /// Returns the total number of frames and datagrams processed.
    pub fn poll_once(&self) -> usize {
        let held = self.process_location_holds();
        let tx = self.poll_sandbox_tx();
        let rx = self.poll_tunnel_rx();
        held + tx + rx
    }

    #[inline]
    fn next_hold_wait(&self) -> Option<Duration> {
        let deadline = self.earliest_hold_deadline_ms.load(Ordering::Acquire);
        if deadline == NO_HOLD_DEADLINE_MS {
            None
        } else {
            Some(Duration::from_millis(
                deadline.saturating_sub(self.clock.now_ms()),
            ))
        }
    }

    /// Expire overdue held frames and re-process held frames whose destination location settled.
    ///
    /// When nothing is held (`earliest_hold_deadline_ms == NO_HOLD_DEADLINE_MS`) and no settle
    /// has been recorded (`!has_settled_locations`), returns immediately after atomic loads with
    /// zero lock acquisitions and zero clock reads. If `settled_locations` overflowed, re-checks
    /// every destination currently holding frames in `HoldQueue` (bounded by
    /// `location_hold_frames_total`); this is sound because a settle only tells the dataplane to
    /// look again, and an unsettled ID is simply re-held under its original deadline.
    fn process_location_holds(&self) -> usize {
        let earliest = self.earliest_hold_deadline_ms.load(Ordering::Acquire);
        let has_settled = self.has_settled_waiters.load(Ordering::Acquire);
        if earliest == NO_HOLD_DEADLINE_MS {
            if !has_settled {
                return 0;
            }
            let mut settled = self
                .settled_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _ = std::mem::take(&mut settled.keys);
            settled.overflowed = false;
            self.has_settled_waiters.store(false, Ordering::Release);
            return 0;
        }

        let now = self.clock.now_ms();
        let mut processed = 0usize;

        // 1. Expire overdue items from the front of the arrival-ordered FIFO (O(1) per expired
        // item; skipped with one atomic load when empty or front is not yet due).
        if earliest <= now {
            let mut expired_dns: Vec<HeldItem> = Vec::new();
            {
                let mut st = self.state.lock().unwrap();
                let mut any = false;
                while let Some(item) = st.hold_queue.pop_expired(now) {
                    any = true;
                    match item.payload {
                        HeldPayload::Data { .. } => {
                            st.stats.location_hold_expired_drops += 1;
                            processed += 1;
                        }
                        HeldPayload::UdpDns { .. } => {
                            expired_dns.push(item);
                        }
                    }
                }
                if any {
                    self.sync_earliest_hold_deadline(&st);
                }
            }
            for item in expired_dns {
                processed += 1;
                let HeldPayload::UdpDns {
                    dns_server_ip,
                    client_ip,
                    client_port,
                    query_offset,
                    query_len,
                } = item.payload
                else {
                    unreachable!();
                };
                self.handle_udp_dns_query(
                    item.src_id,
                    item.src_gen,
                    dns_server_ip,
                    client_ip,
                    client_port,
                    query_offset,
                    query_len,
                    item.frame,
                    now,
                    Some(HeldUdpDns::Expired),
                );
            }
        }

        // 2. Drain settled wait keys (replacing the table via `std::mem::take` so a transient
        // burst never leaves a large allocation behind) and re-process their held items in
        // arrival order.
        if has_settled {
            let (settled_keys, overflowed) = {
                let mut settled = self
                    .settled_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let keys = std::mem::take(&mut settled.keys);
                let overflowed = std::mem::replace(&mut settled.overflowed, false);
                self.has_settled_waiters.store(false, Ordering::Release);
                (keys, overflowed)
            };

            if (overflowed || !settled_keys.is_empty())
                && self.earliest_hold_deadline_ms.load(Ordering::Acquire) != NO_HOLD_DEADLINE_MS
            {
                if overflowed {
                    let waiting = self.state.lock().unwrap().hold_queue.waiting_destinations();
                    for wait_key in &waiting {
                        processed += self.process_settled_dst(wait_key, now);
                    }
                } else {
                    for wait_key in &settled_keys {
                        processed += self.process_settled_dst(wait_key, now);
                    }
                }
            }
        }

        if processed > 0 {
            self.flush_tunnel_tx();
        }
        processed
    }

    fn process_settled_dst(&self, wait_key: &HoldKey, now: u64) -> usize {
        let mut processed = 0usize;
        loop {
            let checked_out = {
                let mut st = self.state.lock().unwrap();
                if st.hold_queue.is_empty() {
                    break;
                }
                st.hold_queue.checkout_next_for_dst(wait_key)
            };
            let Some((idx, item)) = checked_out else {
                break;
            };
            let guard = CheckedOutHoldGuard::new(self, idx);
            processed += 1;
            let reheld_same_dst = match item.payload {
                HeldPayload::Data { dst_id } => self.forward_sandbox_to_sandbox(
                    item.src_id,
                    item.src_gen,
                    dst_id,
                    item.frame,
                    now,
                    Some((guard, item.deadline_ms)),
                ),
                HeldPayload::UdpDns {
                    dns_server_ip,
                    client_ip,
                    client_port,
                    query_offset,
                    query_len,
                } => self.handle_udp_dns_query(
                    item.src_id,
                    item.src_gen,
                    dns_server_ip,
                    client_ip,
                    client_port,
                    query_offset,
                    query_len,
                    item.frame,
                    now,
                    Some(HeldUdpDns::Settled {
                        guard,
                        waiting_on: wait_key.clone(),
                        deadline_ms: item.deadline_ms,
                    }),
                ),
            };
            if reheld_same_dst {
                // `wait_key` is still pending and the head item was restored to the front of
                // `by_dst[wait_key]`; stop draining this key so later frames never leapfrog ahead of
                // it if the fetch completes mid-pass.
                break;
            }
        }
        processed
    }

    /// Run the dataplane until [`Self::stop`], blocking in `epoll` while there is no work.
    ///
    /// One epoll set holds every sandbox's TX ring wake fd, the tunnel socket, and a waker for
    /// registration changes, settled locations, and stop. Ports or transports without a wake fd
    /// are polled every [`POLLED_PORT_INTERVAL`] while idle, and [`SwitchConfig::idle_spin`] keeps
    /// it polling for a while after the last frame. The switch has no timers of its own: lease
    /// fences, TTLs, hold deadlines, and straggler grace are checked against the clock on the
    /// dataplane pass, with `epoll` waking no later than the earliest lease or hold deadline.
    ///
    /// # Concurrency
    ///
    /// The dataplane entry points ([`Self::run`], [`Self::poll_once`], [`Self::poll_sandbox_tx`],
    /// and [`Self::poll_tunnel_rx`]) are for **one thread at a time**. Concurrent callers of
    /// [`Self::run`] serialise on `self.poll`, and after [`Self::stop`] it returns immediately;
    /// callers must not invoke [`Self::poll_once`], [`Self::poll_sandbox_tx`], or
    /// [`Self::poll_tunnel_rx`] concurrently with [`Self::run`]. Per-destination FIFO ordering of
    /// held frames and the settle-before-hold hand-off of settled IDs rely on a single dataplane
    /// caller.
    pub fn run(&self) {
        let mut poll = self.poll.lock().unwrap_or_else(|e| e.into_inner());
        let mut events = Events::with_capacity(256);
        let mut ready: Vec<JobId> = Vec::new();
        let mut woken: Vec<Token> = Vec::new();
        let mut tunnel_ready = true;
        let idle_spin = self.config.idle_spin;
        let mut has_polled = true;
        let mut polled_full = false;
        let mut spin_until: Option<Instant> = None;
        let mut next_lease_wait: Option<Duration> = None;
        let mut next_hold_wait: Option<Duration> = self.next_hold_wait();

        while !self.stop.load(Ordering::Acquire) {
            let idle = ready.is_empty()
                && !tunnel_ready
                && !polled_full
                && !spin_until.is_some_and(|t| Instant::now() < t);
            let timeout = if !idle {
                Some(Duration::ZERO)
            } else {
                let base = has_polled.then_some(POLLED_PORT_INTERVAL);
                [base, next_lease_wait, next_hold_wait]
                    .into_iter()
                    .flatten()
                    .min()
            };
            if let Err(e) = poll.poll(&mut events, timeout)
                && e.kind() != std::io::ErrorKind::Interrupted
            {
                return;
            }
            woken.clear();
            for ev in &events {
                match ev.token() {
                    WAKER_TOKEN => {}
                    TUNNEL_TOKEN => tunnel_ready = true,
                    t => woken.push(t),
                }
            }
            {
                let mut guard = self.state.lock().unwrap();
                let st = &mut *guard;
                st.stats.loop_passes += 1;
                for id in std::mem::take(&mut st.kicked) {
                    schedule(st, id, &mut ready);
                }
                for t in &woken {
                    if let Some(&id) = st.tokens.get(t)
                        && let Some(sb) = st.sandboxes.get(&id)
                    {
                        sb.nic.disarm_tx_wakeup();
                        schedule(st, id, &mut ready);
                    }
                }
                has_polled = self.tunnel_polled || !st.polled.is_empty();
                next_lease_wait = self.notify_expired_leases(st, self.clock.now_ms());
            }
            let mut work = self.process_location_holds();
            let (tx_work, full) = self.service_tx(&mut ready);
            work += tx_work;
            polled_full = full;
            if tunnel_ready || self.tunnel_polled {
                let (rx, drained) = self.drain_tunnel_rx();
                tunnel_ready = !drained;
                work += rx;
            }
            next_hold_wait = self.next_hold_wait();
            if work > 0 && !idle_spin.is_zero() {
                spin_until = Some(Instant::now() + idle_spin);
            }
        }
    }

    /// Make [`Self::run`] return.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.waker.wake();
    }
}

impl EgressReturn for Switch {
    fn deliver(&self, job_id: JobId, frame: NicFrame) -> Result<(), ReturnError> {
        self.deliver_egress_return(job_id, frame)
    }
}
