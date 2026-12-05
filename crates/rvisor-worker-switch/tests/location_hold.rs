#![forbid(unsafe_code)]

//! Integration tests for holding frames and UDP DNS queries while a background
//! [`ResolvingLocationDirectory`] fetch is pending, and answering TCP DNS with `SERVFAIL`.

mod support;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId, WorkerId};
use rvisor_worker_switch::{
    DNS_TYPE_AAAA, DnsMessage, EgressPolicy, ImportAnchor, InMemoryAliasDirectory, InMemoryNicPort,
    LocationAnswer, LocationEntry, LocationFetch, LocationFetchError, LocationLookup,
    LocationResolverConfig, MESH_ID_BIT, ManualClock, MeshMemberships, MeshSet,
    MockUpstreamResolver, MonotonicClock, NicFrame, RCODE_NOERROR, RCODE_NXDOMAIN, RCODE_SERVFAIL,
    RateLimits, ResolvingLocationDirectory, SandboxRegistration, SharedMemNicPort, StandbySwitch,
    Switch, SwitchConfig, SystemMonotonicClock, TransportMeta, UdpTunnelTransport, WardenNicHandle,
    WardenShmNicHandle, build_dns_query, build_ipv6_udp_packet, format_sandbox_internal_name,
    parse_ip_packet,
};
use support::{TcpDnsClient, assert_same_negative_dns_reply, parse_single_aaaa_answer};

const NETWORK: u64 = 42;
const INTER_KEY: [u8; 32] = [0x3C; 32];
const POLICY_KEY: [u8; 32] = [0xA5; 32];
const INTRA_KEY: [u8; 32] = [0x11; 32];
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);

type FetchResult = Result<Option<LocationEntry>, LocationFetchError>;

#[derive(Clone, Debug)]
struct GateEntry {
    blocked: bool,
    permits: usize,
    response: FetchResult,
}

impl Default for GateEntry {
    fn default() -> Self {
        Self {
            blocked: false,
            permits: 0,
            response: Ok(None),
        }
    }
}

struct FakeState {
    default_blocked: bool,
    gates: HashMap<JobId, GateEntry>,
    call_log: Vec<JobId>,
}

struct FakeLocationFetch {
    state: Mutex<FakeState>,
    cvar: Condvar,
}

struct ReleaseOnDrop(Arc<FakeLocationFetch>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

impl FakeLocationFetch {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeState {
                default_blocked: false,
                gates: HashMap::new(),
                call_log: Vec::new(),
            }),
            cvar: Condvar::new(),
        })
    }

    fn new_all_blocked() -> Arc<Self> {
        let fake = Self::new();
        fake.state.lock().unwrap().default_blocked = true;
        fake
    }

    fn call_log(&self) -> Vec<JobId> {
        self.state.lock().unwrap().call_log.clone()
    }

    fn release_on_drop(self: &Arc<Self>) -> ReleaseOnDrop {
        ReleaseOnDrop(Arc::clone(self))
    }

    fn block(&self, job_id: JobId) {
        let mut st = self.state.lock().unwrap();
        let gate = st.gates.entry(job_id).or_default();
        gate.blocked = true;
        gate.permits = 0;
    }

    fn open(&self, job_id: JobId, response: FetchResult) {
        {
            let mut st = self.state.lock().unwrap();
            let gate = st.gates.entry(job_id).or_default();
            gate.blocked = false;
            gate.permits = 0;
            gate.response = response;
        }
        self.cvar.notify_all();
    }

    fn release_once(&self, job_id: JobId, response: FetchResult) {
        {
            let mut st = self.state.lock().unwrap();
            let gate = st.gates.entry(job_id).or_default();
            gate.blocked = true;
            gate.permits += 1;
            gate.response = response;
        }
        self.cvar.notify_all();
    }

    fn release_all(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.default_blocked = false;
            for gate in st.gates.values_mut() {
                gate.blocked = false;
            }
        }
        self.cvar.notify_all();
    }

    fn wait_for_entered(&self, job_id: JobId, min_count: usize) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        let mut st = self.state.lock().unwrap();
        loop {
            let count = st.call_log.iter().filter(|id| **id == job_id).count();
            if count >= min_count {
                return;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for {min_count} fetches of {job_id:?} (got {count})"
            );
            let (guard, _) = self.cvar.wait_timeout(st, rem).unwrap();
            st = guard;
        }
    }
}

impl LocationFetch for FakeLocationFetch {
    fn fetch(&self, job_id: JobId) -> FetchResult {
        let mut st = self.state.lock().unwrap();
        st.call_log.push(job_id);
        self.cvar.notify_all();

        loop {
            let default_blocked = st.default_blocked;
            let blocked = match st.gates.get_mut(&job_id) {
                Some(gate) => {
                    if !gate.blocked {
                        false
                    } else if gate.permits > 0 {
                        gate.permits -= 1;
                        false
                    } else {
                        true
                    }
                }
                None => default_blocked,
            };
            if !blocked {
                return st
                    .gates
                    .get(&job_id)
                    .map(|g| g.response.clone())
                    .unwrap_or(Ok(None));
            }
            st = self.cvar.wait(st).unwrap();
        }
    }
}

fn wait_until(what: &str, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::yield_now();
    }
}

#[track_caller]
fn commit_all_jobs(standby: StandbySwitch, sock: &UnixStream, anchor: ImportAnchor) -> Switch {
    let imported = standby
        .commit_from_peer(sock, anchor)
        .expect("commit_from_peer");
    assert!(
        imported.left_out.is_empty(),
        "left out: {:?}",
        imported.left_out
    );
    imported.switch
}

fn switch_cfg(worker_id: WorkerId) -> SwitchConfig {
    let mut cfg = SwitchConfig::new(worker_id, 1, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto.intra_region_key = Some(INTRA_KEY);
    cfg
}

fn make_switch(
    cfg: SwitchConfig,
    locations: Arc<dyn LocationLookup>,
    aliases: Arc<InMemoryAliasDirectory>,
    clock: Arc<dyn MonotonicClock>,
) -> Arc<Switch> {
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    Arc::new(
        Switch::new(
            cfg,
            Arc::new(UdpTunnelTransport::bind(addr).expect("bind tunnel")),
            locations,
            aliases,
            Arc::new(MockUpstreamResolver::new()),
            clock,
            None,
        )
        .expect("Switch::new"),
    )
}

fn wire_settle_hook(dir: &ResolvingLocationDirectory, sw: &Arc<Switch>) -> mpsc::Receiver<JobId> {
    let (tx, rx) = mpsc::channel();
    let sw_weak = Arc::downgrade(sw);
    dir.set_on_resolved(Box::new(move |id| {
        if let Some(sw) = sw_weak.upgrade() {
            sw.on_location_settled(id);
        }
        let _ = tx.send(id);
    }));
    rx
}

fn register_sandbox(
    sw: &Switch,
    job_id: JobId,
    tenant_id: ProjectId,
    network_id: u64,
    lease_deadline_ms: u64,
    rate_limits: RateLimits,
) -> (Ipv6Addr, WardenNicHandle) {
    let (port, warden) = InMemoryNicPort::pair(256);
    let ip = sw
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id,
            network_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits,
            nic: Arc::new(port),
            imported_state: None,
        })
        .expect("register sandbox");
    (ip, warden)
}

fn loc_entry(
    job_id: JobId,
    sw: &Switch,
    tenant_id: ProjectId,
    environment_id: u32,
    network_id: u64,
    mesh_ids: MeshSet,
) -> LocationEntry {
    LocationEntry {
        job_id,
        worker_id: sw.worker_id(),
        worker_addr: sw.local_tunnel_addr(),
        region_id: sw.region_id(),
        epoch: PlacementEpoch(1),
        tenant_id,
        environment_id,
        network_id,
        mesh_ids,
    }
}

fn udp_frame(src: Ipv6Addr, dst: Ipv6Addr, tag: &[u8]) -> NicFrame {
    NicFrame::new_ip(build_ipv6_udp_packet(src, dst, 40_000, 50_000, tag))
}

fn udp_payload(frame: &NicFrame) -> &[u8] {
    let parsed = parse_ip_packet(&frame.payload).expect("valid IPv6 UDP frame");
    let TransportMeta::Udp {
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected UDP frame");
    };
    &frame.payload[payload_offset..payload_offset + payload_len]
}

fn assert_accounting_identity(sw: &Switch) {
    let st = sw.stats();
    let held_now = sw.held_location_frame_count() as u64;
    let accounted = held_now
        + st.location_hold_released
        + st.location_hold_expired_drops
        + st.location_hold_unregister_drops
        + st.location_miss_drops
        + st.cross_tenant_drops
        + st.lease_fenced_drops
        + st.rate_limited_drops;
    assert_eq!(
        st.location_held_frames,
        accounted,
        "accounting identity violated: held_ever={} vs accounted={} (now={}, released={}, expired={}, unregister={}, miss={}, cross_tenant={}, lease={}, rate={})",
        st.location_held_frames,
        accounted,
        held_now,
        st.location_hold_released,
        st.location_hold_expired_drops,
        st.location_hold_unregister_drops,
        st.location_miss_drops,
        st.cross_tenant_drops,
        st.lease_fenced_drops,
        st.rate_limited_drops,
    );
}

// ============================================================================
// Test 2: Five frames to one pending id + interleaved frames to two pending ids
// ============================================================================

#[test]
fn multiple_frames_and_interleaved_destinations_released_in_arrival_order() {
    let clock = Arc::new(ManualClock::new(1_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let sw1 = make_switch(
        switch_cfg(1),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        aliases,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let settled_rx = wire_settle_hook(&dir, &sw1);

    let job_src = JobId::new(1, 200);
    let job_dst1 = JobId::new(1, 201);
    let job_dst2 = JobId::new(1, 202);
    fake.block(job_dst1);
    fake.block(job_dst2);

    // Give src a tight TX packet burst of exactly 8 frames (5 to dst1 + 3 to dst2) so a second
    // rate-limit charge on release would drop frames!
    let tight_limits = RateLimits {
        bytes_per_sec: 1_000_000,
        burst_bytes: 1_000_000,
        packets_per_sec: 1,
        burst_packets: 8,
    };
    let (ip_src, warden_src) = register_sandbox(&sw1, job_src, 1, NETWORK, u64::MAX, tight_limits);
    let (ip_dst1, warden_dst1) =
        register_sandbox(&sw2, job_dst1, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let (ip_dst2, warden_dst2) =
        register_sandbox(&sw2, job_dst2, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);

    // Send 5 frames to dst1 interleaved with 3 frames to dst2.
    let sequence: Vec<(Ipv6Addr, &[u8])> = vec![
        (ip_dst1, b"d1-0"),
        (ip_dst2, b"d2-0"),
        (ip_dst1, b"d1-1"),
        (ip_dst1, b"d1-2"),
        (ip_dst2, b"d2-1"),
        (ip_dst1, b"d1-3"),
        (ip_dst2, b"d2-2"),
        (ip_dst1, b"d1-4"),
    ];
    for &(dst_ip, tag) in &sequence {
        warden_src
            .tx_send(udp_frame(ip_src, dst_ip, tag))
            .expect("tx_send");
    }

    assert_eq!(sw1.poll_once(), 8);
    assert_eq!(sw1.held_location_frame_count(), 8);
    assert_eq!(sw1.stats().location_held_frames, 8);
    assert_eq!(sw1.stats().location_miss_drops, 0);
    assert_eq!(sw1.stats().rate_limited_drops, 0);
    assert_eq!(dir.lookup_or_pending(job_dst1), LocationAnswer::Pending);
    assert_eq!(dir.lookup_or_pending(job_dst2), LocationAnswer::Pending);

    // Settle dst2 first, verify only dst2's 3 frames arrive in exact order.
    fake.wait_for_entered(job_dst2, 1);
    fake.release_once(
        job_dst2,
        Ok(Some(loc_entry(
            job_dst2,
            &sw2,
            1,
            0,
            NETWORK,
            MeshSet::EMPTY,
        ))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_dst2));

    assert_eq!(sw1.poll_once(), 3);
    assert_eq!(sw1.held_location_frame_count(), 5);
    assert_eq!(sw1.stats().rate_limited_drops, 0);

    let mut rx2 = Vec::new();
    wait_until("dst2 receives 3 frames", || {
        sw2.poll_once();
        warden_dst2.rx_recv_batch(&mut rx2, 16);
        rx2.len() >= 3
    });
    assert_eq!(
        rx2.iter().map(udp_payload).collect::<Vec<_>>(),
        vec![b"d2-0".as_slice(), b"d2-1", b"d2-2"]
    );
    let mut rx1 = Vec::new();
    assert_eq!(warden_dst1.rx_recv_batch(&mut rx1, 16), 0);

    // Now settle dst1; verify all 5 frames arrive in exact arrival order without rate-limit drop.
    fake.wait_for_entered(job_dst1, 1);
    fake.release_once(
        job_dst1,
        Ok(Some(loc_entry(
            job_dst1,
            &sw2,
            1,
            0,
            NETWORK,
            MeshSet::EMPTY,
        ))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_dst1));

    assert_eq!(sw1.poll_once(), 5);
    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().rate_limited_drops, 0);
    assert_eq!(sw1.stats().location_hold_released, 8);

    wait_until("dst1 receives 5 frames", || {
        sw2.poll_once();
        warden_dst1.rx_recv_batch(&mut rx1, 16);
        rx1.len() >= 5
    });
    assert_eq!(
        rx1.iter().map(udp_payload).collect::<Vec<_>>(),
        vec![b"d1-0".as_slice(), b"d1-1", b"d1-2", b"d1-3", b"d1-4"]
    );

    // No duplicates on extra polls.
    assert_eq!(sw1.poll_once(), 0);
    assert_eq!(sw2.poll_once(), 0);
    assert_eq!(warden_dst1.rx_recv_batch(&mut rx1, 8), 0);
    assert_eq!(warden_dst2.rx_recv_batch(&mut rx2, 8), 0);
    assert_accounting_identity(&sw1);
}

// ============================================================================
// Test 3: Absent (Ok(None)) and failed (Err) fetches drop held frames at once
// ============================================================================

#[test]
fn absent_and_failed_fetches_drop_held_frames_immediately_before_deadline() {
    let clock = Arc::new(ManualClock::new(1_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let sw = make_switch(
        switch_cfg(1),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let settled_rx = wire_settle_hook(&dir, &sw);

    let job_src = JobId::new(1, 300);
    let job_absent = JobId::new(1, 301);
    let job_failed = JobId::new(1, 302);
    fake.block(job_absent);
    fake.block(job_failed);

    let (ip_src, warden_src) =
        register_sandbox(&sw, job_src, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let ip_absent = sw.address_config().sandbox_ipv6(job_absent);
    let ip_failed = sw.address_config().sandbox_ipv6(job_failed);

    for i in 0..3u8 {
        warden_src
            .tx_send(udp_frame(ip_src, ip_absent, &[b'a', i]))
            .unwrap();
        warden_src
            .tx_send(udp_frame(ip_src, ip_failed, &[b'f', i]))
            .unwrap();
    }
    assert_eq!(sw.poll_once(), 6);
    assert_eq!(sw.held_location_frame_count(), 6);
    assert_eq!(sw.stats().location_miss_drops, 0);

    // Fetch answers Ok(None) while clock is still at 1_000 (far before deadline 2_000).
    fake.wait_for_entered(job_absent, 1);
    fake.release_once(job_absent, Ok(None));
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_absent));
    assert_eq!(sw.poll_once(), 3);
    assert_eq!(sw.held_location_frame_count(), 3);
    assert_eq!(sw.stats().location_miss_drops, 3);
    assert_eq!(sw.stats().location_hold_expired_drops, 0);

    // Fetch fails with Err while clock is still at 1_000.
    fake.wait_for_entered(job_failed, 1);
    fake.release_once(job_failed, Err(LocationFetchError::new("503")));
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_failed));
    assert_eq!(sw.poll_once(), 3);
    assert_eq!(sw.held_location_frame_count(), 0);
    assert_eq!(sw.stats().location_miss_drops, 6);
    assert_eq!(sw.stats().location_hold_expired_drops, 0);
    assert_eq!(sw.stats().location_hold_released, 0);
    assert_accounting_identity(&sw);
}

// ============================================================================
// Test 4: Unanswered fetch expires at deadline; later frame gets own deadline
// ============================================================================

#[test]
fn unanswered_fetch_expires_at_deadline_and_later_frame_gets_own_deadline() {
    let clock = Arc::new(ManualClock::new(10_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let mut cfg = switch_cfg(1);
    cfg.location_hold_ms = 500;
    let sw = make_switch(
        cfg,
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    let job_src = JobId::new(1, 400);
    let job_dst = JobId::new(1, 401);
    fake.block(job_dst);

    let (ip_src, warden_src) =
        register_sandbox(&sw, job_src, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let ip_dst = sw.address_config().sandbox_ipv6(job_dst);

    // Frame 1 arrives at t = 10_000 -> deadline = 10_500.
    warden_src
        .tx_send(udp_frame(ip_src, ip_dst, b"f1"))
        .unwrap();
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 1);

    // Frame 2 arrives at t = 10_200 -> deadline = 10_700.
    clock.set_ms(10_200);
    warden_src
        .tx_send(udp_frame(ip_src, ip_dst, b"f2"))
        .unwrap();
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 2);

    // Just before frame 1's deadline: neither expired.
    clock.set_ms(10_499);
    assert_eq!(sw.poll_once(), 0);
    assert_eq!(sw.held_location_frame_count(), 2);
    assert_eq!(sw.stats().location_hold_expired_drops, 0);

    // At frame 1's deadline (10_500): frame 1 expires, frame 2 stays held.
    clock.set_ms(10_500);
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 1);
    assert_eq!(sw.stats().location_hold_expired_drops, 1);

    // Just before frame 2's deadline: frame 2 still held.
    clock.set_ms(10_699);
    assert_eq!(sw.poll_once(), 0);
    assert_eq!(sw.held_location_frame_count(), 1);

    // At frame 2's deadline (10_700): frame 2 expires.
    clock.set_ms(10_700);
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 0);
    assert_eq!(sw.stats().location_hold_expired_drops, 2);
    assert_eq!(sw.stats().location_miss_drops, 0);
    assert_accounting_identity(&sw);
}

// ============================================================================
// Test 5: Budgets (per-sandbox frames/bytes, total frames/bytes, isolation)
// ============================================================================

#[test]
fn hold_budgets_enforce_per_sandbox_and_total_frames_and_bytes() {
    let clock = Arc::new(ManualClock::new(1_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let small_len = build_ipv6_udp_packet(
        Ipv6Addr::LOCALHOST,
        Ipv6Addr::LOCALHOST,
        40_000,
        50_000,
        b"s0",
    )
    .len();
    let large_len = build_ipv6_udp_packet(
        Ipv6Addr::LOCALHOST,
        Ipv6Addr::LOCALHOST,
        40_000,
        50_000,
        &[b'L'; 400],
    )
    .len();

    let mut cfg = switch_cfg(1);
    cfg.location_hold_frames_per_sandbox = 3;
    cfg.location_hold_bytes_per_sandbox = small_len * 3 + 10; // fits 3 small frames (150B), rejects 1 large frame
    cfg.location_hold_frames_total = 4;
    cfg.location_hold_bytes_total = small_len * 3 + 100; // after sb1 holds 3 small frames, 100B remain globally

    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let sw1 = make_switch(
        cfg,
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        aliases,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let settled_rx = wire_settle_hook(&dir, &sw1);

    let sb1 = JobId::new(1, 501);
    let sb2 = JobId::new(1, 502);
    let dst = JobId::new(1, 503);
    fake.block(dst);

    let (ip1, w1) = register_sandbox(&sw1, sb1, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let (ip2, w2) = register_sandbox(&sw1, sb2, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let (ip_dst, w_dst) = register_sandbox(&sw2, dst, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);

    // 1. Large frame exceeds sb1's per-sandbox byte budget -> dropped immediately.
    assert!(large_len > small_len * 3 + 10);
    w1.tx_send(udp_frame(ip1, ip_dst, &[b'L'; 400])).unwrap();
    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().location_hold_overflow_drops, 1);

    // 2. Three small frames fill sb1's per-sandbox frame budget; 4th overflows.
    for tag in [b"a0", b"a1", b"a2", b"a3"] {
        w1.tx_send(udp_frame(ip1, ip_dst, tag)).unwrap();
    }
    assert_eq!(sw1.poll_once(), 4);
    assert_eq!(sw1.held_location_frame_count(), 3);
    assert_eq!(sw1.stats().location_held_frames, 3);
    assert_eq!(sw1.stats().location_hold_overflow_drops, 2);

    // 3. sb2 is NOT affected by sb1's per-sandbox cap:
    //    - A medium frame (120B) fits sb2's per-sandbox cap (160B) but exceeds the remaining
    //      total byte budget (100B left) -> overflows on total_bytes.
    let med_payload_len = 120 - (small_len - 2);
    assert!(small_len - 2 + med_payload_len <= small_len * 3 + 10);
    assert!(small_len - 2 + med_payload_len > 100);
    w2.tx_send(udp_frame(ip2, ip_dst, &vec![b'M'; med_payload_len]))
        .unwrap();
    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.stats().location_hold_overflow_drops, 3);

    //    - One small frame (50B) from sb2 fits total_frames (=4) and total_bytes (200 <= 250);
    //      a 2nd small frame (50B <= 50B remaining bytes) hits total_frames (=4).
    w2.tx_send(udp_frame(ip2, ip_dst, b"b0")).unwrap();
    w2.tx_send(udp_frame(ip2, ip_dst, b"b1")).unwrap();
    assert_eq!(sw1.poll_once(), 2);
    assert_eq!(sw1.held_location_frame_count(), 4);
    assert_eq!(sw1.stats().location_held_frames, 4);
    assert_eq!(sw1.stats().location_hold_overflow_drops, 4);

    // Settle dst: the 4 earlier frames (a0, a1, a2, b0) are released; none of the dropped ones.
    fake.wait_for_entered(dst, 1);
    fake.release_once(
        dst,
        Ok(Some(loc_entry(dst, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(dst));
    assert_eq!(sw1.poll_once(), 4);
    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().location_hold_released, 4);

    let mut rx = Vec::new();
    wait_until("4 earlier frames delivered", || {
        sw2.poll_once();
        w_dst.rx_recv_batch(&mut rx, 16);
        rx.len() >= 4
    });
    assert_eq!(
        rx.iter().map(udp_payload).collect::<Vec<_>>(),
        vec![b"a0".as_slice(), b"a1", b"a2", b"b0"]
    );
    assert_accounting_identity(&sw1);
}

// ============================================================================
// Test 6: Unregister, re-register, move-out, live-upgrade handover, lease fence
// ============================================================================

#[test]
fn unregister_reregister_move_out_upgrade_and_lease_fence_while_held() {
    let clock = Arc::new(ManualClock::new(1_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let mut cfg1 = switch_cfg(1);
    cfg1.location_hold_ms = 10_000;
    let sw1 = make_switch(
        cfg1,
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        aliases,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let settled_rx = wire_settle_hook(&dir, &sw1);

    let sb_unreg = JobId::new(1, 601);
    let sb_move = JobId::new(1, 602);
    let sb_lease = JobId::new(1, 603);
    let dst = JobId::new(1, 604);
    fake.block(dst);

    let (ip_unreg, w_unreg) =
        register_sandbox(&sw1, sb_unreg, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let (ip_move, w_move) =
        register_sandbox(&sw1, sb_move, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let (ip_lease, w_lease) =
        register_sandbox(&sw1, sb_lease, 1, NETWORK, 5_000, RateLimits::UNLIMITED);
    let (ip_dst, w_dst) = register_sandbox(&sw2, dst, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);

    // Hold frames from all three sources.
    w_unreg
        .tx_send(udp_frame(ip_unreg, ip_dst, b"old-unreg"))
        .unwrap();
    w_move
        .tx_send(udp_frame(ip_move, ip_dst, b"old-move"))
        .unwrap();
    w_lease
        .tx_send(udp_frame(ip_lease, ip_dst, b"old-lease"))
        .unwrap();
    assert_eq!(sw1.poll_once(), 3);
    assert_eq!(sw1.held_location_frame_count(), 3);

    // 1. Unregister sb_unreg, then re-register the SAME JobId!
    assert!(sw1.unregister_sandbox(sb_unreg).is_some());
    assert_eq!(sw1.held_location_frame_count(), 2);
    assert_eq!(sw1.stats().location_hold_unregister_drops, 1);

    let (ip_rereg, w_rereg) =
        register_sandbox(&sw1, sb_unreg, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    assert_eq!(ip_rereg, ip_unreg);
    w_rereg
        .tx_send(udp_frame(ip_rereg, ip_dst, b"new-rereg"))
        .unwrap();
    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.held_location_frame_count(), 3);

    // 2. begin_move_out on sb_move drops its held frame under location_hold_unregister_drops.
    sw1.begin_move_out(
        sb_move,
        0,
        sw2.worker_id(),
        sw2.local_tunnel_addr(),
        sw2.region_id(),
        PlacementEpoch(2),
    )
    .expect("begin_move_out");
    assert_eq!(sw1.held_location_frame_count(), 2);
    assert_eq!(sw1.stats().location_hold_unregister_drops, 2);

    // 3. Advance clock past sb_lease's lease_deadline_ms (5_000), still before hold deadline (11_000).
    clock.set_ms(5_000);

    // Settle dst: only the NEW frame from re-registered sb_unreg is sent; sb_lease is fenced.
    fake.wait_for_entered(dst, 1);
    fake.release_once(
        dst,
        Ok(Some(loc_entry(dst, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(dst));
    assert_eq!(sw1.poll_once(), 2);
    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().location_hold_released, 1);
    assert_eq!(sw1.stats().lease_fenced_drops, 1);
    assert_eq!(sw1.stats().location_hold_unregister_drops, 2);

    let mut rx = Vec::new();
    wait_until("only new-rereg delivered", || {
        sw2.poll_once();
        w_dst.rx_recv_batch(&mut rx, 8);
        !rx.is_empty()
    });
    sw2.poll_once();
    w_dst.rx_recv_batch(&mut rx, 8);
    assert_eq!(rx.len(), 1);
    assert_eq!(udp_payload(&rx[0]), b"new-rereg");
    assert_accounting_identity(&sw1);

    // 4. Live-upgrade handover drops any held frames on the retiring switch and counts them.
    // Unregister the non-SHM sandboxes (which currently have no held frames) and register a
    // SharedMemNicPort sandbox, since live-upgrade handover requires SHM NIC ports.
    assert!(sw1.unregister_sandbox(sb_unreg).is_some());
    assert!(sw1.unregister_sandbox(sb_lease).is_some());
    let sb_upg = JobId::new(1, 606);
    let (ip_upg, mut w_upg) = register_shm(&sw1, sb_upg);
    let dst2 = JobId::new(1, 605);
    fake.block(dst2);
    let ip_dst2 = sw1.address_config().sandbox_ipv6(dst2);
    w_upg
        .tx_send(&udp_frame(ip_upg, ip_dst2, b"pre-upgrade"))
        .unwrap();
    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.held_location_frame_count(), 1);

    let (sock_a, sock_b) = UnixStream::pair().expect("unix pair");
    let (accept, accepted) = mpsc::channel();
    let sw1_for_handover = Arc::clone(&sw1);
    let sender = thread::spawn(move || {
        sw1_for_handover
            .send_upgrade_prepare(&sock_a)
            .expect("send_upgrade_prepare");
        accepted.recv().unwrap();
        sw1_for_handover
            .commit_upgrade_handover(&sock_a)
            .expect("commit_upgrade_handover");
    });
    let standby = StandbySwitch::recv_upgrade_prepare(
        switch_cfg(1),
        Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap()),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        None,
        &sock_b,
        0,
    )
    .expect("recv_upgrade_prepare");
    let anchor = standby.import_anchor();
    accept.send(()).unwrap();
    let new_sw = commit_all_jobs(standby, &sock_b, anchor);
    sender.join().unwrap();

    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().location_hold_unregister_drops, 3);
    assert_eq!(new_sw.held_location_frame_count(), 0);
    assert_accounting_identity(&sw1);
}

// ============================================================================
// Test 7: Peer check failure (different tenant / no shared mesh) -> cross_tenant_drops
// ============================================================================

#[test]
fn held_frame_dropped_under_cross_tenant_counter_when_peer_check_fails() {
    let clock = Arc::new(ManualClock::new(1_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let sw1 = make_switch(
        switch_cfg(1),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        aliases,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let settled_rx = wire_settle_hook(&dir, &sw1);

    let sb_a = JobId::new(1, 701);
    let sb_b = JobId::new(1, 702);
    fake.block(sb_b);

    let (ip_a, w_a) = register_sandbox(&sw1, sb_a, 1, 100, u64::MAX, RateLimits::UNLIMITED);
    let (ip_b, w_b) = register_sandbox(&sw2, sb_b, 2, 200, u64::MAX, RateLimits::UNLIMITED);

    w_a.tx_send(udp_frame(ip_a, ip_b, b"forbidden")).unwrap();
    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.held_location_frame_count(), 1);

    fake.wait_for_entered(sb_b, 1);
    fake.release_once(
        sb_b,
        Ok(Some(loc_entry(sb_b, &sw2, 2, 0, 200, MeshSet::EMPTY))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(sb_b));

    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().cross_tenant_drops, 1);
    assert_eq!(sw1.stats().location_hold_released, 0);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
    let mut rx = Vec::new();
    sw2.poll_once();
    assert_eq!(w_b.rx_recv_batch(&mut rx, 4), 0);
    assert_accounting_identity(&sw1);
}

// ============================================================================
// Test 8: invalidate while held re-queues under original deadline, next fetch releases
// ============================================================================

#[test]
fn invalidate_while_held_requeues_under_original_deadline_and_next_fetch_releases() {
    // Subtest A: invalidate fires hook, frames go back to Pending, second fetch releases them.
    {
        let clock = Arc::new(ManualClock::new(1_000));
        let fake = FakeLocationFetch::new();
        let dir = Arc::new(ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig::default(),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        ));
        let _guard = fake.release_on_drop();

        let aliases = Arc::new(InMemoryAliasDirectory::new());
        let mut cfg = switch_cfg(1);
        cfg.location_hold_ms = 1_000;
        let sw1 = make_switch(
            cfg,
            Arc::clone(&dir) as Arc<dyn LocationLookup>,
            Arc::clone(&aliases),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let sw2 = make_switch(
            switch_cfg(2),
            Arc::clone(&dir) as Arc<dyn LocationLookup>,
            aliases,
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let settled_rx = wire_settle_hook(&dir, &sw1);

        let sb_a = JobId::new(1, 801);
        let sb_b = JobId::new(1, 802);
        fake.block(sb_b);

        let (ip_a, w_a) = register_sandbox(&sw1, sb_a, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
        let (ip_b, w_b) = register_sandbox(&sw2, sb_b, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);

        // Two frames held at t = 1_000 (deadline = 2_000).
        w_a.tx_send(udp_frame(ip_a, ip_b, b"first")).unwrap();
        w_a.tx_send(udp_frame(ip_a, ip_b, b"second")).unwrap();
        assert_eq!(sw1.poll_once(), 2);
        assert_eq!(sw1.held_location_frame_count(), 2);

        // First fetch enters, then invalidate marks it stale, then first fetch returns and is
        // discarded -> settle hook fires!
        fake.wait_for_entered(sb_b, 1);
        assert!(!dir.invalidate(sb_b));
        clock.set_ms(1_600);
        fake.release_once(
            sb_b,
            Ok(Some(loc_entry(sb_b, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
        );
        assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(sb_b));

        // Re-processing checks the head item for sb_b, enqueues a second fetch, restores the
        // head item to the front of sb_b's list, and stops draining sb_b (1 item touched) so
        // the second frame cannot leapfrog ahead while sb_b is still pending; neither frame is
        // double-counted in location_held_frames.
        assert_eq!(sw1.poll_once(), 1);
        assert_eq!(sw1.held_location_frame_count(), 2);
        assert_eq!(sw1.stats().location_held_frames, 2);
        assert_eq!(sw1.stats().location_hold_released, 0);
        fake.wait_for_entered(sb_b, 2);

        // Release the second fetch at t = 1_900 (still before original deadline 2_000).
        clock.set_ms(1_900);
        fake.release_once(
            sb_b,
            Ok(Some(loc_entry(sb_b, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
        );
        assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(sb_b));

        assert_eq!(sw1.poll_once(), 2);
        assert_eq!(sw1.held_location_frame_count(), 0);
        assert_eq!(sw1.stats().location_hold_released, 2);

        let mut rx = Vec::new();
        wait_until("both frames delivered in order", || {
            sw2.poll_once();
            w_b.rx_recv_batch(&mut rx, 8);
            rx.len() >= 2
        });
        assert_eq!(
            rx.iter().map(udp_payload).collect::<Vec<_>>(),
            vec![b"first".as_slice(), b"second"]
        );
        assert_accounting_identity(&sw1);
    }

    // Subtest B: verify deadline is NOT extended when re-held after invalidate!
    {
        let clock = Arc::new(ManualClock::new(1_000));
        let fake = FakeLocationFetch::new();
        let dir = Arc::new(ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig::default(),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        ));
        let _guard = fake.release_on_drop();

        let mut cfg = switch_cfg(1);
        cfg.location_hold_ms = 1_000;
        let sw = make_switch(
            cfg,
            Arc::clone(&dir) as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let settled_rx = wire_settle_hook(&dir, &sw);

        let sb_a = JobId::new(1, 803);
        let sb_b = JobId::new(1, 804);
        fake.block(sb_b);

        let (ip_a, w_a) = register_sandbox(&sw, sb_a, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
        let ip_b = sw.address_config().sandbox_ipv6(sb_b);

        // Held at t = 1_000 -> original deadline = 2_000.
        w_a.tx_send(udp_frame(ip_a, ip_b, b"original-deadline"))
            .unwrap();
        assert_eq!(sw.poll_once(), 1);
        fake.wait_for_entered(sb_b, 1);

        // Invalidate at t = 1_700 -> re-held at t = 1_700; deadline must STILL be 2_000 (not 2_700).
        clock.set_ms(1_700);
        assert!(!dir.invalidate(sb_b));
        fake.release_once(sb_b, Ok(None));
        assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(sb_b));
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 1);
        fake.wait_for_entered(sb_b, 2);

        // At t = 2_000 (original deadline), frame expires immediately!
        clock.set_ms(2_000);
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 0);
        assert_eq!(sw.stats().location_hold_expired_drops, 1);
        assert_accounting_identity(&sw);
    }
}

// ============================================================================
// Test 9: DNS over UDP (positive, absent, deadline, two-candidate alias) & TCP (SERVFAIL)
// ============================================================================

fn send_udp_dns_query(
    sw: &Switch,
    warden: &WardenNicHandle,
    src_ip: Ipv6Addr,
    src_port: u16,
    txid: u16,
    name: &str,
) {
    let dns_ip = sw.address_config().dns_ipv6;
    let query = build_dns_query(txid, name, DNS_TYPE_AAAA);
    let pkt = build_ipv6_udp_packet(src_ip, dns_ip, src_port, 53, &query);
    warden.tx_send(NicFrame::new_ip(pkt)).expect("send udp dns");
}

fn try_recv_udp_dns_reply(sw: &Switch, warden: &WardenNicHandle) -> Option<(Vec<u8>, DnsMessage)> {
    let mut out = Vec::new();
    if warden.rx_recv_batch(&mut out, 1) == 0 {
        return None;
    }
    let frame = out.pop().unwrap();
    let parsed = parse_ip_packet(&frame.payload).expect("valid IPv6 DNS reply");
    assert_eq!(parsed.src_ip, IpAddr::V6(sw.address_config().dns_ipv6));
    let TransportMeta::Udp {
        src_port: 53,
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected UDP/53 reply");
    };
    let wire = frame.payload[payload_offset..payload_offset + payload_len].to_vec();
    let msg = DnsMessage::parse(&wire).expect("valid DNS reply");
    Some((wire, msg))
}

#[test]
fn dns_udp_hold_settle_absent_deadline_two_candidates_and_tcp_servfail() {
    let clock = Arc::new(ManualClock::new(10_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let mut cfg = switch_cfg(1);
    cfg.location_hold_ms = 500;
    let sw1 = make_switch(
        cfg,
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let settled_rx = wire_settle_hook(&dir, &sw1);

    let mesh_a = MESH_ID_BIT | 0x9001;
    let sb_asker = JobId::new(1, 900);
    let (ip_asker, w_asker) =
        register_sandbox(&sw1, sb_asker, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    sw1.set_mesh_memberships(
        sb_asker,
        0,
        MeshMemberships::named(&[(mesh_a, "alpha")]).unwrap(),
    )
    .expect("mesh asker");

    // Reference negative answer for an unknown name (no location fetch needed).
    let unknown_name = "does-not-exist.rvisor.internal";
    send_udp_dns_query(&sw1, &w_asker, ip_asker, 53_000, 1, unknown_name);
    assert_eq!(sw1.poll_once(), 1);
    let (unk_wire, unk_msg) = try_recv_udp_dns_reply(&sw1, &w_asker).expect("unknown reply");
    assert_eq!(unk_msg.rcode(), RCODE_NXDOMAIN);

    // 1. UDP query for remote job while pending -> NO reply until fetch returns, then positive AAAA.
    let job_ok = JobId::new(1, 901);
    let ip_ok = sw1.address_config().sandbox_ipv6(job_ok);
    let name_ok = format_sandbox_internal_name(job_ok);
    fake.block(job_ok);

    send_udp_dns_query(&sw1, &w_asker, ip_asker, 53_001, 2, &name_ok);
    assert_eq!(sw1.poll_once(), 1);
    assert!(
        try_recv_udp_dns_reply(&sw1, &w_asker).is_none(),
        "must not reply while pending"
    );
    assert_eq!(sw1.held_location_frame_count(), 1);

    fake.wait_for_entered(job_ok, 1);
    fake.release_once(
        job_ok,
        Ok(Some(loc_entry(job_ok, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_ok));
    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.held_location_frame_count(), 0);
    let (_, ok_msg) = try_recv_udp_dns_reply(&sw1, &w_asker).expect("positive reply");
    assert_eq!(ok_msg.id, 2);
    assert_eq!(ok_msg.rcode(), RCODE_NOERROR);
    assert_eq!(parse_single_aaaa_answer(&ok_msg), ip_ok);

    // 2. UDP query with fetch answering Ok(None) -> byte-identical negative answer before deadline.
    let job_nf = JobId::new(1, 902);
    let name_nf = format_sandbox_internal_name(job_nf);
    fake.block(job_nf);

    send_udp_dns_query(&sw1, &w_asker, ip_asker, 53_002, 3, &name_nf);
    assert_eq!(sw1.poll_once(), 1);
    assert!(try_recv_udp_dns_reply(&sw1, &w_asker).is_none());

    fake.wait_for_entered(job_nf, 1);
    fake.release_once(job_nf, Ok(None));
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_nf));
    assert_eq!(sw1.poll_once(), 1);
    let (nf_wire, nf_msg) = try_recv_udp_dns_reply(&sw1, &w_asker).expect("negative reply");
    assert_eq!(nf_msg.id, 3);
    assert_same_negative_dns_reply(
        &name_nf,
        &nf_wire,
        &nf_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );

    // 3. UDP query with fetch never returning -> NO reply before deadline, byte-identical negative
    //    answer at deadline.
    let job_hang = JobId::new(1, 903);
    let name_hang = format_sandbox_internal_name(job_hang);
    fake.block(job_hang);

    send_udp_dns_query(&sw1, &w_asker, ip_asker, 53_003, 4, &name_hang);
    assert_eq!(sw1.poll_once(), 1);
    assert!(try_recv_udp_dns_reply(&sw1, &w_asker).is_none());

    clock.set_ms(10_499);
    assert_eq!(sw1.poll_once(), 0);
    assert!(try_recv_udp_dns_reply(&sw1, &w_asker).is_none());

    clock.set_ms(10_500);
    assert_eq!(sw1.poll_once(), 1);
    let (hang_wire, hang_msg) =
        try_recv_udp_dns_reply(&sw1, &w_asker).expect("deadline negative reply");
    assert_eq!(hang_msg.id, 4);
    assert_same_negative_dns_reply(
        &name_hang,
        &hang_wire,
        &hang_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    assert_eq!(sw1.stats().location_hold_expired_drops, 1);

    // 4. UDP short-alias query naming TWO jobs (home network + mesh_a), one local/known and one
    //    pending -> ONE reply after both are known!
    let job_home = JobId::new(1, 904);
    let job_mesh = JobId::new(1, 905);
    let (_ip_home, _w_home) =
        register_sandbox(&sw1, job_home, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    fake.block(job_mesh);
    aliases.set_alias(1, 0, NETWORK, "svc", job_home);
    aliases.set_alias(1, 0, mesh_a, "svc", job_mesh);

    send_udp_dns_query(&sw1, &w_asker, ip_asker, 53_004, 5, "svc.rvisor.internal");
    assert_eq!(sw1.poll_once(), 1);
    assert!(
        try_recv_udp_dns_reply(&sw1, &w_asker).is_none(),
        "must wait for the pending candidate before answering"
    );
    assert_eq!(sw1.stats().dns_ambiguous_alias, 0);

    // Resolve job_mesh as reachable on mesh_a -> both candidates are now known and distinct ->
    // single NXDOMAIN reply with dns_ambiguous_alias == 1.
    fake.wait_for_entered(job_mesh, 1);
    fake.release_once(
        job_mesh,
        Ok(Some(loc_entry(
            job_mesh,
            &sw2,
            1,
            0,
            NETWORK + 99,
            MeshSet::new(&[mesh_a]).unwrap(),
        ))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_mesh));
    assert_eq!(sw1.poll_once(), 1);
    let (amb_wire, amb_msg) = try_recv_udp_dns_reply(&sw1, &w_asker).expect("ambiguous reply");
    assert_eq!(amb_msg.id, 5);
    assert_same_negative_dns_reply(
        "svc.rvisor.internal",
        &amb_wire,
        &amb_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    assert_eq!(sw1.stats().dns_ambiguous_alias, 1);
    assert!(
        try_recv_udp_dns_reply(&sw1, &w_asker).is_none(),
        "must produce exactly one reply"
    );

    // Also test two-candidate alias where BOTH candidates are pending (chain across two settles),
    // and the second settles Absent -> single positive reply for the first!
    let job_p1 = JobId::new(1, 906);
    let job_p2 = JobId::new(1, 907);
    let ip_p1 = sw1.address_config().sandbox_ipv6(job_p1);
    fake.block(job_p1);
    fake.block(job_p2);
    aliases.set_alias(1, 0, NETWORK, "dual", job_p1);
    aliases.set_alias(1, 0, mesh_a, "dual", job_p2);

    send_udp_dns_query(&sw1, &w_asker, ip_asker, 53_005, 6, "dual.rvisor.internal");
    assert_eq!(sw1.poll_once(), 1);
    assert!(try_recv_udp_dns_reply(&sw1, &w_asker).is_none());

    // First candidate settles Found; query re-holds waiting on second candidate!
    fake.wait_for_entered(job_p1, 1);
    fake.release_once(
        job_p1,
        Ok(Some(loc_entry(job_p1, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_p1));
    assert_eq!(sw1.poll_once(), 1);
    assert!(
        try_recv_udp_dns_reply(&sw1, &w_asker).is_none(),
        "must still wait for second pending candidate"
    );

    // Second candidate settles Absent -> single positive reply with ip_p1!
    fake.wait_for_entered(job_p2, 1);
    fake.release_once(job_p2, Ok(None));
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_p2));
    assert_eq!(sw1.poll_once(), 1);
    let (_, dual_msg) = try_recv_udp_dns_reply(&sw1, &w_asker).expect("dual reply");
    assert_eq!(dual_msg.id, 6);
    assert_eq!(dual_msg.rcode(), RCODE_NOERROR);
    assert_eq!(parse_single_aaaa_answer(&dual_msg), ip_p1);
    assert!(try_recv_udp_dns_reply(&sw1, &w_asker).is_none());

    // 5. DNS over TCP while pending -> SERVFAIL + dns_pending_servfail == 1; retry after fetch
    //    succeeds with positive AAAA.
    let job_tcp = JobId::new(1, 908);
    let ip_tcp = sw1.address_config().sandbox_ipv6(job_tcp);
    let name_tcp = format_sandbox_internal_name(job_tcp);
    fake.block(job_tcp);

    let mut tcp = TcpDnsClient::open(&sw1, &w_asker, ip_asker, 54_001);
    let (_, msg_sf) = tcp.query_aaaa_wire(&sw1, &w_asker, 7, &name_tcp);
    assert_eq!(msg_sf.rcode(), RCODE_SERVFAIL);
    assert_eq!(msg_sf.answers.len(), 0);
    assert_eq!(sw1.stats().dns_pending_servfail, 1);
    assert_eq!(sw1.held_location_frame_count(), 0);

    fake.wait_for_entered(job_tcp, 1);
    fake.release_once(
        job_tcp,
        Ok(Some(loc_entry(
            job_tcp,
            &sw2,
            1,
            0,
            NETWORK,
            MeshSet::EMPTY,
        ))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_tcp));

    let (_, msg_ok) = tcp.query_aaaa_wire(&sw1, &w_asker, 8, &name_tcp);
    assert_eq!(msg_ok.rcode(), RCODE_NOERROR);
    assert_eq!(parse_single_aaaa_answer(&msg_ok), ip_tcp);
    assert_eq!(sw1.stats().dns_pending_servfail, 1);
    tcp.close(&sw1, &w_asker);

    assert_accounting_identity(&sw1);
}

// ============================================================================
// Test 10: Switch::run() releases on waker, expires on timeout, and stays idle
// ============================================================================

struct RunningSwitch {
    sw: Arc<Switch>,
    handle: Option<JoinHandle<()>>,
}

impl RunningSwitch {
    fn start(sw: &Arc<Switch>) -> Self {
        let bg = Arc::clone(sw);
        let handle = thread::spawn(move || bg.run());
        Self {
            sw: Arc::clone(sw),
            handle: Some(handle),
        }
    }
}

impl Drop for RunningSwitch {
    fn drop(&mut self) {
        self.sw.stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn settle_idle(sw: &Switch) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut last = sw.stats().loop_passes;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
        let now = sw.stats().loop_passes;
        if now == last {
            return true;
        }
        last = now;
    }
    false
}

fn register_shm(sw: &Switch, job_id: JobId) -> (Ipv6Addr, WardenShmNicHandle) {
    let (port, warden) = SharedMemNicPort::pair().expect("shm pair");
    let ip = sw
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id: 1,
            network_id: NETWORK,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .expect("register shm sandbox");
    (ip, warden)
}

#[test]
fn event_loop_releases_on_waker_expires_on_timeout_and_stays_idle() {
    let clock = Arc::new(SystemMonotonicClock::new());
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let mut cfg1 = switch_cfg(1);
    cfg1.location_hold_ms = 300;
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let sw1 = make_switch(
        cfg1,
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        aliases,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw1_weak = Arc::downgrade(&sw1);
    dir.set_on_resolved(Box::new(move |id| {
        if let Some(sw) = sw1_weak.upgrade() {
            sw.on_location_settled(id);
        }
    }));

    let job_a = JobId::new(1, 1001);
    let job_b = JobId::new(1, 1002);
    let job_exp = JobId::new(1, 1003);
    fake.block(job_b);
    fake.block(job_exp);

    let (ip_a, mut wa) = register_shm(&sw1, job_a);
    let (ip_b, mut wb) = register_shm(&sw2, job_b);
    let ip_exp = sw1.address_config().sandbox_ipv6(job_exp);

    let _run1 = RunningSwitch::start(&sw1);
    let _run2 = RunningSwitch::start(&sw2);

    // 1. Idle switch with nothing held makes zero extra loop passes (as tests/event_loop.rs does).
    assert!(settle_idle(&sw1), "sw1 never went idle");
    assert!(settle_idle(&sw2), "sw2 never went idle");
    let before = sw1.stats().loop_passes;
    thread::sleep(Duration::from_millis(250));
    assert_eq!(sw1.stats().loop_passes, before, "idle switch woke up");

    // 2. Held frame released without any other traffic (woken solely by on_location_settled).
    let pkt = udp_frame(ip_a, ip_b, b"waker-release");
    wa.tx_send(&pkt).expect("tx_send");
    fake.wait_for_entered(job_b, 1);
    wait_until("frame held in sw1", || sw1.held_location_frame_count() == 1);

    fake.release_once(
        job_b,
        Ok(Some(loc_entry(job_b, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
    );
    let got = wb
        .recv_blocking(Some(Duration::from_secs(3)))
        .expect("held frame must be woken and delivered without other traffic");
    assert_eq!(udp_payload(&got), b"waker-release");
    assert_eq!(sw1.stats().location_hold_released, 1);

    // 3. Held frame expires without any other traffic (woken solely by epoll timeout).
    wa.tx_send(&udp_frame(ip_a, ip_exp, b"timeout-expire"))
        .expect("tx_send expire");
    fake.wait_for_entered(job_exp, 1);
    wait_until("expired without any other traffic", || {
        sw1.stats().location_hold_expired_drops == 1 && sw1.held_location_frame_count() == 0
    });

    // 4. After expiry, switch returns to completely idle (no further passes).
    assert!(settle_idle(&sw1), "sw1 never returned to idle after expiry");
    let after = sw1.stats().loop_passes;
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        sw1.stats().loop_passes,
        after,
        "switch kept waking after expiry"
    );
    assert_accounting_identity(&sw1);
}

// ============================================================================
// Test 11: Accounting identity across a fixed-seed randomised mix
// ============================================================================

struct Lcg(u64);

impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

#[test]
fn accounting_identity_holds_across_randomised_mix() {
    let clock = Arc::new(ManualClock::new(1_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig {
            workers: 16,
            negative_ttl: Duration::from_secs(10),
            error_backoff: Duration::from_secs(10),
            ..LocationResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let mut cfg = switch_cfg(1);
    cfg.location_hold_ms = 400;
    cfg.location_hold_frames_per_sandbox = 8;
    cfg.location_hold_frames_total = 24;

    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let sw1 = make_switch(
        cfg,
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        aliases,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let settled_rx = wire_settle_hook(&dir, &sw1);

    // Register 4 source sandboxes (one with a finite lease that will expire mid-run).
    let mut sources: Vec<(JobId, Ipv6Addr, WardenNicHandle, bool)> = Vec::new();
    for i in 0..4u64 {
        let id = JobId::new(2, 100 + i);
        let lease = if i == 3 { 1_350 } else { u64::MAX };
        let (ip, w) = register_sandbox(&sw1, id, 1, NETWORK, lease, RateLimits::UNLIMITED);
        sources.push((id, ip, w, true));
    }

    // 16 remote destination IDs across different scripted behaviours:
    //  0..4:  Found (same tenant/network -> released)
    //  4..7:  Found (different tenant -> cross_tenant_drops)
    //  7..10: Absent (Ok(None) -> location_miss_drops)
    //  10..12: Failed (Err -> location_miss_drops)
    //  12..14: Never returns (expires -> location_hold_expired_drops)
    //  14..16: Invalidated once, then Found
    let dst_ids: Vec<JobId> = (0..16u64).map(|i| JobId::new(2, 500 + i)).collect();
    for &id in &dst_ids {
        fake.block(id);
    }

    let mut rng = Lcg(0xDEAD_BEEF_CAFE_BABEu64);
    let mut ever_requested = [false; 16];
    let mut invalidated_once = [false; 16];
    let mut released_dst = [false; 16];
    let mut unreg_done = false;
    let mut settled_seen = std::collections::HashSet::new();

    let wait_settled =
        |target: JobId, seen: &mut std::collections::HashSet<JobId>, rx: &mpsc::Receiver<JobId>| {
            while !seen.contains(&target) {
                let id = rx
                    .recv_timeout(WAIT_TIMEOUT)
                    .expect("timed out waiting for opened destination to settle");
                seen.insert(id);
            }
        };

    for step in 0..120u64 {
        let now = 1_000 + step * 5;
        clock.set_ms(now);

        // Send 2 frames per step from active, non-lease-expired sources (so fresh frames don't
        // hit lease_fenced_drops before reaching hold_queue) to pending destinations.
        for _ in 0..2 {
            let s_idx = rng.next_usize(sources.len());
            if !sources[s_idx].3 || (s_idx == 3 && now >= 1_350) {
                continue;
            }
            let d_idx = rng.next_usize(dst_ids.len());
            let dst_id = dst_ids[d_idx];
            // Only send to destinations not yet settled (so fresh misses don't mix with held misses).
            if released_dst[d_idx] {
                continue;
            }
            let (src_id, src_ip, ref w, _) = sources[s_idx];
            let _ = src_id;
            ever_requested[d_idx] = true;
            if rng.next_usize(5) == 0 {
                // UDP DNS query for dst_id
                send_udp_dns_query(
                    &sw1,
                    w,
                    src_ip,
                    55_000 + (step as u16 % 1000),
                    (step as u16).wrapping_add(1),
                    &format_sandbox_internal_name(dst_id),
                );
            } else {
                let dst_ip = sw1.address_config().sandbox_ipv6(dst_id);
                let _ = w.tx_send(udp_frame(src_ip, dst_ip, &step.to_le_bytes()));
            }
        }
        sw1.poll_once();

        // Periodically settle / invalidate destinations, and unregister + re-register source 2.
        if step == 45 && !unreg_done {
            unreg_done = true;
            let id = sources[2].0;
            let _ = sw1.unregister_sandbox(id);
            let (ip, w) = register_sandbox(&sw1, id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
            sources[2] = (id, ip, w, true);
        }

        for (d_idx, &dst_id) in dst_ids.iter().enumerate() {
            if released_dst[d_idx] || !ever_requested[d_idx] {
                continue;
            }
            match d_idx {
                0..=3 if step >= 30 + (d_idx as u64) * 5 => {
                    fake.open(
                        dst_id,
                        Ok(Some(loc_entry(dst_id, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
                    );
                    wait_settled(dst_id, &mut settled_seen, &settled_rx);
                    released_dst[d_idx] = true;
                }
                4..=6 if step >= 20 + (d_idx as u64) * 3 => {
                    fake.open(
                        dst_id,
                        Ok(Some(loc_entry(dst_id, &sw2, 99, 0, 999, MeshSet::EMPTY))),
                    );
                    wait_settled(dst_id, &mut settled_seen, &settled_rx);
                    released_dst[d_idx] = true;
                }
                7..=9 if step >= 25 + (d_idx as u64) * 5 => {
                    fake.open(dst_id, Ok(None));
                    wait_settled(dst_id, &mut settled_seen, &settled_rx);
                    released_dst[d_idx] = true;
                }
                10..=11 if step >= 20 + (d_idx as u64) * 5 => {
                    fake.open(dst_id, Err(LocationFetchError::new("err")));
                    wait_settled(dst_id, &mut settled_seen, &settled_rx);
                    released_dst[d_idx] = true;
                }
                14..=15 if !invalidated_once[d_idx] && step >= 20 => {
                    fake.wait_for_entered(dst_id, 1);
                    invalidated_once[d_idx] = true;
                    dir.invalidate(dst_id);
                    fake.release_once(dst_id, Ok(None));
                    wait_settled(dst_id, &mut settled_seen, &settled_rx);
                    settled_seen.remove(&dst_id);
                }
                14..=15 if invalidated_once[d_idx] && step >= 50 => {
                    fake.open(
                        dst_id,
                        Ok(Some(loc_entry(dst_id, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
                    );
                    released_dst[d_idx] = true;
                }
                _ => {}
            }
        }

        while let Ok(id) = settled_rx.try_recv() {
            settled_seen.insert(id);
        }
        sw1.poll_once();
        sw2.poll_once();
        assert_accounting_identity(&sw1);
    }

    // Open any invalidate-then-found destinations (14..=15) whose release step was not hit.
    for d_idx in 14..=15 {
        if !released_dst[d_idx] {
            let dst_id = dst_ids[d_idx];
            fake.open(
                dst_id,
                Ok(Some(loc_entry(dst_id, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
            );
            released_dst[d_idx] = true;
        }
    }

    // Ensure every opened destination settles before advancing the clock past hold deadlines.
    wait_until("opened destinations settled", || {
        while let Ok(id) = settled_rx.try_recv() {
            settled_seen.insert(id);
        }
        sw1.poll_once();
        sw2.poll_once();
        dir.stats().pending <= 2
    });
    sw1.poll_once();
    sw2.poll_once();
    assert_accounting_identity(&sw1);

    // Drain any remaining fetches and advance past hold deadline so every held frame terminates.
    fake.release_all();
    wait_until("resolver drained", || dir.stats().pending == 0);
    clock.advance_ms(5_000);
    for _ in 0..10 {
        sw1.poll_once();
        sw2.poll_once();
    }

    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_accounting_identity(&sw1);

    let st = sw1.stats();
    assert!(st.location_held_frames > 0, "expected held frames");
    assert!(st.location_hold_released > 0, "expected released frames");
    assert!(
        st.location_hold_expired_drops > 0,
        "expected expired drops, stats={st:?}"
    );
    assert!(
        st.location_miss_drops > 0,
        "expected miss drops, stats={st:?}"
    );
    assert!(
        st.cross_tenant_drops > 0,
        "expected cross-tenant drops, stats={st:?}"
    );
}

// ============================================================================
// Test 12: Stress — 4 threads calling on_location_settled with random IDs while
//          Switch::run() holds and releases frames; no deadlock, identity holds
// ============================================================================

#[test]
fn stress_concurrent_on_location_settled_with_running_dataplane() {
    let clock = Arc::new(SystemMonotonicClock::new());
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig {
            workers: 4,
            ..LocationResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let mut cfg = switch_cfg(1);
    cfg.location_hold_ms = 10_000;
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let sw1 = make_switch(
        cfg,
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        aliases,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw1_weak = Arc::downgrade(&sw1);
    dir.set_on_resolved(Box::new(move |id| {
        if let Some(sw) = sw1_weak.upgrade() {
            sw.on_location_settled(id);
        }
    }));

    let src_id = JobId::new(3, 1);
    let (ip_src, mut w_src) = register_shm(&sw1, src_id);

    const DSTS: u64 = 12;
    let mut dst_ids = Vec::new();
    let mut dst_ips = Vec::new();
    let mut dst_wardens = Vec::new();
    for i in 0..DSTS {
        let id = JobId::new(3, 100 + i);
        let (ip, w) = register_shm(&sw2, id);
        fake.block(id);
        dst_ids.push(id);
        dst_ips.push(ip);
        dst_wardens.push(w);
    }

    let run1 = RunningSwitch::start(&sw1);
    let run2 = RunningSwitch::start(&sw2);

    // 4 threads hammering on_location_settled with random IDs while dataplane runs.
    struct SpammerGuard {
        stop: Arc<AtomicBool>,
        handles: Vec<JoinHandle<u64>>,
    }

    impl SpammerGuard {
        fn join_and_assert(mut self) {
            self.stop.store(true, Ordering::Release);
            for h in self.handles.drain(..) {
                assert!(h.join().unwrap() > 0);
            }
        }
    }

    impl Drop for SpammerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    let start_barrier = Arc::new(Barrier::new(5));
    let stop_spammers = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for t in 0..4u64 {
        let sw = Arc::clone(&sw1);
        let barrier = Arc::clone(&start_barrier);
        let stop = Arc::clone(&stop_spammers);
        handles.push(thread::spawn(move || {
            let mut rng = Lcg(0x1234_5678_9ABC_DEF0u64 ^ (t << 32));
            let mut calls = 0u64;
            barrier.wait();
            loop {
                let seq = rng.next_u64() % 200;
                sw.on_location_settled(JobId::new(3, seq));
                calls += 1;
                if calls.is_multiple_of(64) {
                    if calls >= 256 && stop.load(Ordering::Acquire) {
                        break;
                    }
                    thread::yield_now();
                }
            }
            calls
        }));
    }
    let spammers = SpammerGuard {
        stop: Arc::clone(&stop_spammers),
        handles,
    };
    start_barrier.wait();

    // Send 3 frames to each of the 12 destinations while they are blocked.
    for (idx, &dst_ip) in dst_ips.iter().enumerate() {
        for n in 0..3u8 {
            w_src
                .tx_send(&udp_frame(ip_src, dst_ip, &[idx as u8, n]))
                .expect("tx_send");
        }
    }

    // Wait until all 36 frames are held (or wait briefly for them to enter the hold queue),
    // then settle half as Found, a quarter as Absent, a quarter as Err.
    wait_until("all 36 frames held", || {
        sw1.stats().location_held_frames == 36
    });
    for (idx, &dst_id) in dst_ids.iter().enumerate() {
        if idx < 6 {
            fake.open(
                dst_id,
                Ok(Some(loc_entry(dst_id, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
            );
        } else if idx < 9 {
            fake.open(dst_id, Ok(None));
        } else {
            fake.open(dst_id, Err(LocationFetchError::new("stress-err")));
        }
    }

    wait_until("all 36 held frames settled", || {
        sw1.held_location_frame_count() == 0
    });

    spammers.join_and_assert();

    // Verify all 18 released frames arrive on sw2's first 6 destinations.
    for (idx, w) in dst_wardens.iter_mut().take(6).enumerate() {
        for expected_n in 0..3u8 {
            let f = w
                .recv_blocking(Some(Duration::from_secs(3)))
                .expect("expected released frame on sw2");
            assert_eq!(udp_payload(&f), &[idx as u8, expected_n]);
        }
    }

    drop(run1);
    drop(run2);

    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().location_held_frames, 36);
    assert_eq!(sw1.stats().location_hold_released, 18);
    assert_eq!(sw1.stats().location_miss_drops, 18);
    assert_accounting_identity(&sw1);
}

// ============================================================================
// Test 13: settled_locations bound, overflow fallback, stopped & retired switches
// ============================================================================

struct ScriptedLocationLookup {
    answers: Mutex<HashMap<JobId, LocationAnswer>>,
}

impl ScriptedLocationLookup {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(HashMap::new()),
        })
    }

    fn set(&self, id: JobId, answer: LocationAnswer) {
        self.answers.lock().unwrap().insert(id, answer);
    }
}

impl LocationLookup for ScriptedLocationLookup {
    fn lookup(&self, job_id: JobId) -> Option<LocationEntry> {
        match self.lookup_or_pending(job_id) {
            LocationAnswer::Found(e) => Some(e),
            LocationAnswer::Pending | LocationAnswer::Absent => None,
        }
    }

    fn lookup_or_pending(&self, job_id: JobId) -> LocationAnswer {
        self.answers
            .lock()
            .unwrap()
            .get(&job_id)
            .copied()
            .unwrap_or(LocationAnswer::Absent)
    }
}

#[test]
fn settled_locations_is_bounded_overflow_releases_held_and_ignores_stopped_or_retired() {
    // Part A: 10,000 distinct settles with nothing held and dataplane not polled stay capped at
    // max(location_hold_frames_total, 1024); an overflowed ID held later is released in one
    // poll_once. Verify both the 1024 floor (frames_total = 16 -> cap = 1024) and larger cap
    // (default frames_total = 4096 -> cap = 4096).
    for (frames_total, expected_cap) in [(16usize, 1024usize), (4096usize, 4096usize)] {
        let clock = Arc::new(ManualClock::new(1_000));
        let locs = ScriptedLocationLookup::new();
        let mut cfg1 = switch_cfg(1);
        cfg1.location_hold_frames_total = frames_total;
        let sw1 = make_switch(
            cfg1,
            Arc::clone(&locs) as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let sw2 = make_switch(
            switch_cfg(2),
            Arc::clone(&locs) as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );

        let src_id = JobId::new(9, 1);
        let dropped_dst_id = JobId::new(9, 9_999);
        let (ip_src, w_src) =
            register_sandbox(&sw1, src_id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
        let (ip_dst, w_dst) = register_sandbox(
            &sw2,
            dropped_dst_id,
            1,
            NETWORK,
            u64::MAX,
            RateLimits::UNLIMITED,
        );
        // Drain the settle recorded by register_sandbox so we start with an empty set.
        assert_eq!(sw1.poll_once(), 0);
        assert_eq!(sw1.settled_location_count(), 0);

        // 10,000 distinct settles with nothing held and dataplane not polled.
        for seq in 10..10_010u64 {
            sw1.on_location_settled(JobId::new(9, seq));
        }
        assert_eq!(sw1.settled_location_count(), expected_cap);

        // Hold one frame for `dropped_dst_id` (seq 9_999, well past `expected_cap` so its settle
        // was dropped by overflow) via poll_sandbox_tx (simulating the settle-before-hold window).
        locs.set(dropped_dst_id, LocationAnswer::Pending);
        w_src
            .tx_send(udp_frame(ip_src, ip_dst, b"overflow-released"))
            .unwrap();
        assert_eq!(sw1.poll_sandbox_tx(), 1);
        assert_eq!(sw1.held_location_frame_count(), 1);
        assert_eq!(sw1.settled_location_count(), expected_cap);

        // Lookup now resolves Found; ONE poll_once drains the overflow flag and releases it.
        locs.set(
            dropped_dst_id,
            LocationAnswer::Found(loc_entry(
                dropped_dst_id,
                &sw2,
                1,
                0,
                NETWORK,
                MeshSet::EMPTY,
            )),
        );
        assert_eq!(sw1.poll_once(), 1);
        assert_eq!(sw1.held_location_frame_count(), 0);
        assert_eq!(sw1.settled_location_count(), 0);
        assert_eq!(sw1.stats().location_hold_released, 1);

        let mut rx = Vec::new();
        wait_until("overflow-released frame delivered", || {
            sw2.poll_once();
            w_dst.rx_recv_batch(&mut rx, 4);
            !rx.is_empty()
        });
        assert_eq!(udp_payload(&rx[0]), b"overflow-released");
        assert_accounting_identity(&sw1);

        // Part B: settles on a stopped switch are not recorded.
        sw1.stop();
        sw1.on_location_settled(JobId::new(9, 50_001));
        assert_eq!(sw1.settled_location_count(), 0);
    }

    // Part C: after retire_for_upgrade_commit the set is empty and further settles are ignored.
    let clock = Arc::new(ManualClock::new(2_000));
    let locs = ScriptedLocationLookup::new();
    let sw_old = make_switch(
        switch_cfg(1),
        Arc::clone(&locs) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let _ = register_shm(&sw_old, JobId::new(9, 70_000));
    sw_old.on_location_settled(JobId::new(9, 70_001));
    assert!(sw_old.settled_location_count() >= 1);

    let (sock_a, sock_b) = UnixStream::pair().expect("unix pair");
    let (accept, accepted) = mpsc::channel();
    let sw_old_bg = Arc::clone(&sw_old);
    let sender = thread::spawn(move || {
        sw_old_bg
            .send_upgrade_prepare(&sock_a)
            .expect("send_upgrade_prepare");
        accepted.recv().unwrap();
        sw_old_bg
            .commit_upgrade_handover(&sock_a)
            .expect("commit_upgrade_handover");
    });
    let standby = StandbySwitch::recv_upgrade_prepare(
        switch_cfg(1),
        Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap()),
        Arc::clone(&locs) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        None,
        &sock_b,
        0,
    )
    .expect("recv_upgrade_prepare");
    let anchor = standby.import_anchor();
    accept.send(()).unwrap();
    let _sw_new = commit_all_jobs(standby, &sock_b, anchor);
    sender.join().unwrap();

    assert_eq!(sw_old.settled_location_count(), 0);
    sw_old.on_location_settled(JobId::new(9, 70_002));
    assert_eq!(sw_old.settled_location_count(), 0);
}

// ============================================================================
// Test 14: Unregister + re-register same JobId while release lookup is paused
// ============================================================================

struct GatedReleaseState {
    calls: usize,
    entered_release: bool,
    released: bool,
    entry: LocationEntry,
}

struct GatedReleaseLookup {
    target: JobId,
    state: Mutex<GatedReleaseState>,
    cvar: Condvar,
}

struct UnblockGatedOnDrop(Arc<GatedReleaseLookup>);

impl Drop for UnblockGatedOnDrop {
    fn drop(&mut self) {
        self.0.unblock_release();
    }
}

impl GatedReleaseLookup {
    fn new(target: JobId, entry: LocationEntry) -> Arc<Self> {
        Arc::new(Self {
            target,
            state: Mutex::new(GatedReleaseState {
                calls: 0,
                entered_release: false,
                released: false,
                entry,
            }),
            cvar: Condvar::new(),
        })
    }

    fn unblock_on_drop(self: &Arc<Self>) -> UnblockGatedOnDrop {
        UnblockGatedOnDrop(Arc::clone(self))
    }

    fn wait_entered_release(&self) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        let mut st = self.state.lock().unwrap();
        while !st.entered_release {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for release lookup gate");
            let (guard, _) = self.cvar.wait_timeout(st, rem).unwrap();
            st = guard;
        }
    }

    fn unblock_release(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.released = true;
        self.cvar.notify_all();
    }
}

impl LocationLookup for GatedReleaseLookup {
    fn lookup(&self, job_id: JobId) -> Option<LocationEntry> {
        if job_id == self.target {
            Some(self.state.lock().unwrap().entry)
        } else {
            None
        }
    }

    fn lookup_or_pending(&self, job_id: JobId) -> LocationAnswer {
        if job_id != self.target {
            return LocationAnswer::Absent;
        }
        let mut st = self.state.lock().unwrap();
        st.calls += 1;
        if st.calls == 1 {
            return LocationAnswer::Pending;
        }
        if st.calls == 2 {
            st.entered_release = true;
            self.cvar.notify_all();
            while !st.released {
                st = self.cvar.wait(st).unwrap();
            }
        }
        LocationAnswer::Found(st.entry)
    }
}

#[test]
fn unregister_reregister_during_release_lookup_drops_checked_out_data_frame() {
    let clock = Arc::new(ManualClock::new(1_000));
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::new(rvisor_worker_switch::InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let src_id = JobId::new(10, 1);
    let dst_id = JobId::new(10, 2);
    let (ip_dst, w_dst) =
        register_sandbox(&sw2, dst_id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);

    let gated = GatedReleaseLookup::new(
        dst_id,
        loc_entry(dst_id, &sw2, 1, 0, NETWORK, MeshSet::EMPTY),
    );
    let _unblock = gated.unblock_on_drop();
    let sw1 = make_switch(
        switch_cfg(1),
        Arc::clone(&gated) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    let (ip_src, w_src_old) =
        register_sandbox(&sw1, src_id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    w_src_old
        .tx_send(udp_frame(ip_src, ip_dst, b"stale-gen-data"))
        .unwrap();
    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.held_location_frame_count(), 1);

    sw1.on_location_settled(dst_id);
    let sw1_bg = Arc::clone(&sw1);
    let poller = thread::spawn(move || sw1_bg.poll_once());

    // Pause inside release-time lookup_or_pending; unregister and re-register SAME src_id.
    gated.wait_entered_release();
    assert!(sw1.unregister_sandbox(src_id).is_some());
    let (ip_src_new, w_src_new) =
        register_sandbox(&sw1, src_id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    assert_eq!(ip_src_new, ip_src);
    gated.unblock_release();
    assert_eq!(poller.join().unwrap(), 1);

    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().location_hold_unregister_drops, 1);
    assert_eq!(sw1.stats().location_hold_released, 0);
    assert_eq!(sw1.stats().tunnel_tx_datagrams, 0);
    let mut rx = Vec::new();
    sw2.poll_once();
    assert_eq!(w_dst.rx_recv_batch(&mut rx, 8), 0);

    // A fresh frame from the new registration is delivered cleanly.
    w_src_new
        .tx_send(udp_frame(ip_src_new, ip_dst, b"fresh-gen-data"))
        .unwrap();
    assert_eq!(sw1.poll_once(), 1);
    wait_until("fresh frame delivered to dst", || {
        sw2.poll_once();
        w_dst.rx_recv_batch(&mut rx, 8);
        !rx.is_empty()
    });
    assert_eq!(rx.len(), 1);
    assert_eq!(udp_payload(&rx[0]), b"fresh-gen-data");
    assert_accounting_identity(&sw1);
}

#[test]
fn unregister_reregister_during_release_lookup_drops_checked_out_udp_dns() {
    let clock = Arc::new(ManualClock::new(1_000));
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::new(rvisor_worker_switch::InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let src_id = JobId::new(10, 11);
    let dst_id = JobId::new(10, 12);
    let (ip_dst, _w_dst) =
        register_sandbox(&sw2, dst_id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);

    let gated = GatedReleaseLookup::new(
        dst_id,
        loc_entry(dst_id, &sw2, 1, 0, NETWORK, MeshSet::EMPTY),
    );
    let _unblock = gated.unblock_on_drop();
    let sw1 = make_switch(
        switch_cfg(1),
        Arc::clone(&gated) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    let (ip_src, w_src_old) =
        register_sandbox(&sw1, src_id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let dst_name = format_sandbox_internal_name(dst_id);
    send_udp_dns_query(&sw1, &w_src_old, ip_src, 53_101, 101, &dst_name);
    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.held_location_frame_count(), 1);
    assert!(try_recv_udp_dns_reply(&sw1, &w_src_old).is_none());

    sw1.on_location_settled(dst_id);
    let sw1_bg = Arc::clone(&sw1);
    let poller = thread::spawn(move || sw1_bg.poll_once());

    gated.wait_entered_release();
    assert!(sw1.unregister_sandbox(src_id).is_some());
    let (ip_src_new, w_src_new) =
        register_sandbox(&sw1, src_id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    assert_eq!(ip_src_new, ip_src);
    gated.unblock_release();
    assert_eq!(poller.join().unwrap(), 1);

    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().location_hold_unregister_drops, 1);
    assert_eq!(sw1.stats().location_hold_released, 0);
    assert!(
        try_recv_udp_dns_reply(&sw1, &w_src_new).is_none(),
        "stale registration DNS reply must not reach new registration NIC"
    );
    assert!(try_recv_udp_dns_reply(&sw1, &w_src_old).is_none());

    // A fresh UDP DNS query from the new registration gets its positive AAAA answer.
    send_udp_dns_query(&sw1, &w_src_new, ip_src_new, 53_202, 202, &dst_name);
    assert_eq!(sw1.poll_once(), 1);
    let (_, msg) = try_recv_udp_dns_reply(&sw1, &w_src_new).expect("fresh registration DNS reply");
    assert_eq!(msg.id, 202);
    assert_eq!(msg.rcode(), RCODE_NOERROR);
    assert_eq!(parse_single_aaaa_answer(&msg), ip_dst);
    assert_accounting_identity(&sw1);
}

// ============================================================================
// Test 15: TCP DNS with location_hold_ms == 0 treats Pending as Absent
// ============================================================================

#[test]
fn tcp_dns_with_location_hold_disabled_treats_pending_as_absent() {
    let clock = Arc::new(ManualClock::new(10_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let mut cfg = switch_cfg(1);
    cfg.location_hold_ms = 0;
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let sw1 = make_switch(
        cfg,
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        aliases,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let settled_rx = wire_settle_hook(&dir, &sw1);

    let sb_asker = JobId::new(11, 1);
    let job_tcp = JobId::new(11, 2);
    let (ip_asker, w_asker) =
        register_sandbox(&sw1, sb_asker, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let ip_tcp = sw1.address_config().sandbox_ipv6(job_tcp);
    let name_tcp = format_sandbox_internal_name(job_tcp);
    fake.block(job_tcp);

    let mut tcp = TcpDnsClient::open(&sw1, &w_asker, ip_asker, 54_100);
    let unknown_name = "does-not-exist.rvisor.internal";
    let (unk_wire, unk_msg) = tcp.query_aaaa_wire(&sw1, &w_asker, 1, unknown_name);
    assert_eq!(unk_msg.rcode(), RCODE_NXDOMAIN);

    // With location_hold_ms == 0, Pending is treated as Absent (NXDOMAIN, not SERVFAIL).
    let (pend_wire, pend_msg) = tcp.query_aaaa_wire(&sw1, &w_asker, 2, &name_tcp);
    assert_same_negative_dns_reply(
        &name_tcp,
        &pend_wire,
        &pend_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    assert_eq!(sw1.stats().dns_pending_servfail, 0);
    assert_eq!(sw1.held_location_frame_count(), 0);

    // Once the background fetch completes, a retry on the same TCP session returns AAAA.
    fake.wait_for_entered(job_tcp, 1);
    fake.release_once(
        job_tcp,
        Ok(Some(loc_entry(
            job_tcp,
            &sw2,
            1,
            0,
            NETWORK,
            MeshSet::EMPTY,
        ))),
    );
    assert_eq!(settled_rx.recv_timeout(WAIT_TIMEOUT), Ok(job_tcp));

    let (_, ok_msg) = tcp.query_aaaa_wire(&sw1, &w_asker, 3, &name_tcp);
    assert_eq!(ok_msg.rcode(), RCODE_NOERROR);
    assert_eq!(parse_single_aaaa_answer(&ok_msg), ip_tcp);
    assert_eq!(sw1.stats().dns_pending_servfail, 0);
    tcp.close(&sw1, &w_asker);
}

// ============================================================================
// Test 16: Hold deadline clamped to u64::MAX - 1 near u64::MAX
// ============================================================================

#[test]
fn hold_deadline_clamped_near_u64_max_does_not_collide_with_sentinel() {
    let clock = Arc::new(ManualClock::new(u64::MAX - 10));
    let locs = ScriptedLocationLookup::new();
    let mut cfg1 = switch_cfg(1);
    cfg1.location_hold_ms = 1_000;
    let sw1 = make_switch(
        cfg1,
        Arc::clone(&locs) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&locs) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    let src_id = JobId::new(12, 1);
    let dst_settle = JobId::new(12, 2);
    let dst_expire = JobId::new(12, 3);
    let dst_dns = JobId::new(12, 4);
    let (ip_src, w_src) =
        register_sandbox(&sw1, src_id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let (ip_settle, w_settle) = register_sandbox(
        &sw2,
        dst_settle,
        1,
        NETWORK,
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    let ip_expire = sw1.address_config().sandbox_ipv6(dst_expire);
    let ip_dns = sw1.address_config().sandbox_ipv6(dst_dns);

    locs.set(dst_settle, LocationAnswer::Pending);
    locs.set(dst_expire, LocationAnswer::Pending);
    locs.set(dst_dns, LocationAnswer::Pending);

    // At now = u64::MAX - 10 with hold_ms = 1_000, unclamped saturating_add would be u64::MAX
    // (the empty sentinel); clamped deadline is u64::MAX - 1.
    w_src
        .tx_send(udp_frame(ip_src, ip_settle, b"near-max-data"))
        .unwrap();
    w_src
        .tx_send(udp_frame(ip_src, ip_expire, b"near-max-expire"))
        .unwrap();
    send_udp_dns_query(
        &sw1,
        &w_src,
        ip_src,
        53_900,
        900,
        &format_sandbox_internal_name(dst_dns),
    );
    assert_eq!(sw1.poll_once(), 3);
    assert_eq!(sw1.held_location_frame_count(), 3);

    // Settling dst_settle and dst_dns while clock is still u64::MAX - 10 releases both!
    locs.set(
        dst_settle,
        LocationAnswer::Found(loc_entry(dst_settle, &sw2, 1, 0, NETWORK, MeshSet::EMPTY)),
    );
    locs.set(
        dst_dns,
        LocationAnswer::Found(loc_entry(dst_dns, &sw2, 1, 0, NETWORK, MeshSet::EMPTY)),
    );
    sw1.on_location_settled(dst_settle);
    sw1.on_location_settled(dst_dns);
    assert_eq!(sw1.poll_once(), 2);
    assert_eq!(sw1.held_location_frame_count(), 1);
    assert_eq!(sw1.stats().location_hold_released, 2);

    let mut rx = Vec::new();
    wait_until("near-max-data delivered", || {
        sw2.poll_once();
        w_settle.rx_recv_batch(&mut rx, 4);
        !rx.is_empty()
    });
    assert_eq!(udp_payload(&rx[0]), b"near-max-data");

    let (_, dns_msg) = try_recv_udp_dns_reply(&sw1, &w_src).expect("near-max DNS reply");
    assert_eq!(dns_msg.id, 900);
    assert_eq!(dns_msg.rcode(), RCODE_NOERROR);
    assert_eq!(parse_single_aaaa_answer(&dns_msg), ip_dns);

    // Advancing clock to u64::MAX - 1 expires dst_expire cleanly.
    clock.set_ms(u64::MAX - 1);
    assert_eq!(sw1.poll_once(), 1);
    assert_eq!(sw1.held_location_frame_count(), 0);
    assert_eq!(sw1.stats().location_hold_expired_drops, 1);
    assert_accounting_identity(&sw1);
}

// ============================================================================
// Test 17: Local registration while held delivers via local path with checks & RX limiter
// ============================================================================

#[test]
fn local_registration_while_held_delivers_via_local_path_with_checks_and_rx_limiter() {
    let clock = Arc::new(ManualClock::new(1_000));
    let fake = FakeLocationFetch::new();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let sw = make_switch(
        switch_cfg(1),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let _settled_rx = wire_settle_hook(&dir, &sw);

    let src_id = JobId::new(13, 1);
    let dst_ok = JobId::new(13, 2);
    let dst_cross = JobId::new(13, 3);
    fake.block(dst_ok);
    fake.block(dst_cross);

    let (ip_src, w_src) =
        register_sandbox(&sw, src_id, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let ip_ok = sw.address_config().sandbox_ipv6(dst_ok);
    let ip_cross = sw.address_config().sandbox_ipv6(dst_cross);

    // Hold 2 frames for dst_ok and 1 frame for dst_cross while remote fetches stay blocked.
    w_src.tx_send(udp_frame(ip_src, ip_ok, b"local-0")).unwrap();
    w_src.tx_send(udp_frame(ip_src, ip_ok, b"local-1")).unwrap();
    w_src
        .tx_send(udp_frame(ip_src, ip_cross, b"cross-denied"))
        .unwrap();
    assert_eq!(sw.poll_once(), 3);
    assert_eq!(sw.held_location_frame_count(), 3);

    // Register dst_ok locally with a 1-packet RX burst and dst_cross in a different tenant/network;
    // directory fetches remain blocked and never settle!
    let rx_one_pkt = RateLimits {
        bytes_per_sec: 1_000_000,
        burst_bytes: 1_000_000,
        packets_per_sec: 1,
        burst_packets: 1,
    };
    let (ip_ok_reg, w_ok) = register_sandbox(&sw, dst_ok, 1, NETWORK, u64::MAX, rx_one_pkt);
    assert_eq!(ip_ok_reg, ip_ok);
    let (ip_cross_reg, w_cross) =
        register_sandbox(&sw, dst_cross, 99, 999, u64::MAX, RateLimits::UNLIMITED);
    assert_eq!(ip_cross_reg, ip_cross);

    // One poll_once releases all 3 held frames through the local path without any directory settle.
    assert_eq!(sw.poll_once(), 3);
    assert_eq!(sw.held_location_frame_count(), 0);
    assert_eq!(sw.stats().local_forwarded_frames, 1);
    assert_eq!(sw.stats().location_hold_released, 1);
    assert_eq!(sw.stats().rate_limited_drops, 1);
    assert_eq!(sw.stats().cross_tenant_drops, 1);
    assert_eq!(sw.stats().tunnel_tx_datagrams, 0);

    let mut rx_ok = Vec::new();
    assert_eq!(w_ok.rx_recv_batch(&mut rx_ok, 8), 1);
    assert_eq!(udp_payload(&rx_ok[0]), b"local-0");
    let mut rx_cross = Vec::new();
    assert_eq!(w_cross.rx_recv_batch(&mut rx_cross, 8), 0);
    assert_accounting_identity(&sw);
}

#[test]
fn a_scanning_sandbox_does_not_take_the_resolver_queue_from_another_sandbox() {
    let clock = Arc::new(ManualClock::new(1_000));
    let fake = FakeLocationFetch::new_all_blocked();
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let sw1 = make_switch(
        switch_cfg(1),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        Arc::clone(&aliases),
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let sw2 = make_switch(
        switch_cfg(2),
        Arc::clone(&dir) as Arc<dyn LocationLookup>,
        aliases,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let _settled_rx = wire_settle_hook(&dir, &sw1);

    let scanner = JobId::new(1, 3_001);
    let victim = JobId::new(1, 3_002);
    let remote = JobId::new(1, 3_003);
    let named = JobId::new(1, 3_004);
    let (ip_scanner, w_scanner) =
        register_sandbox(&sw1, scanner, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let (ip_victim, w_victim) =
        register_sandbox(&sw1, victim, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);
    let (ip_remote, w_remote) =
        register_sandbox(&sw2, remote, 1, NETWORK, u64::MAX, RateLimits::UNLIMITED);

    // The scan: one frame to each of 100 unknown job IDs, every fetch unanswered.
    for i in 0..100u64 {
        let dst = sw1.address_config().sandbox_ipv6(JobId::new(1, 80_000 + i));
        w_scanner
            .tx_send(udp_frame(ip_scanner, dst, b"scan"))
            .expect("send scan frame");
    }
    wait_until("scan frames processed", || {
        sw1.poll_once();
        let st = sw1.stats();
        st.location_held_frames + st.location_miss_drops == 100
    });
    let st = sw1.stats();
    assert_eq!(st.location_held_frames, 32);
    assert_eq!(st.location_miss_drops, 68);
    let rs = dir.stats();
    assert_eq!(rs.misses_enqueued, 32);
    assert_eq!(rs.misses_dropped_requester, 68);
    assert_eq!(rs.misses_dropped_full, 0);

    // Another sandbox's first frame to a remote job, and its DNS query for a remote job's name,
    // still get a fetch each.
    w_victim
        .tx_send(udp_frame(ip_victim, ip_remote, b"hello"))
        .expect("send victim frame");
    let name = format_sandbox_internal_name(named);
    send_udp_dns_query(&sw1, &w_victim, ip_victim, 53_100, 7, &name);
    wait_until("victim frame and query held", || {
        sw1.poll_once();
        sw1.held_location_frame_count() == 34
    });
    let rs = dir.stats();
    assert_eq!(rs.misses_enqueued, 34);
    assert_eq!(rs.pending, 34);
    assert_eq!(rs.misses_dropped_requester, 68);
    assert_eq!(sw1.stats().location_miss_drops, 68);

    // The directory answers: nothing for the scanned IDs, a placement for the other two.
    fake.open(
        remote,
        Ok(Some(loc_entry(remote, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
    );
    fake.open(
        named,
        Ok(Some(loc_entry(named, &sw2, 1, 0, NETWORK, MeshSet::EMPTY))),
    );
    fake.release_all();
    wait_until("fetches settle and held items leave", || {
        sw1.poll_once();
        dir.stats().pending == 0 && sw1.held_location_frame_count() == 0
    });

    let mut rx = Vec::new();
    wait_until("victim frame delivered over the tunnel", || {
        sw2.poll_once();
        w_remote.rx_recv_batch(&mut rx, 8) > 0
    });
    assert_eq!(rx.len(), 1);
    assert_eq!(udp_payload(&rx[0]), b"hello");

    let (_, reply) = try_recv_udp_dns_reply(&sw1, &w_victim).expect("dns reply for the victim");
    assert_eq!(reply.id, 7);
    assert_eq!(reply.rcode(), RCODE_NOERROR);
    assert_eq!(
        parse_single_aaaa_answer(&reply),
        sw1.address_config().sandbox_ipv6(named)
    );

    let log = fake.call_log();
    assert_eq!(log.len(), 34);
    let scanned = log
        .iter()
        .filter(|id| (80_000..80_100).contains(&id.sequence))
        .count();
    assert_eq!(scanned, 32);
    assert_eq!(log.iter().filter(|id| **id == remote).count(), 1);
    assert_eq!(log.iter().filter(|id| **id == named).count(), 1);
    assert_eq!(dir.stats().requesters_charged, 0);
    // 68 scan frames were never held; the 32 held ones were dropped when their fetch said absent.
    let st = sw1.stats();
    assert_eq!(st.location_held_frames, 34);
    assert_eq!(st.location_hold_released, 2);
    assert_eq!(st.location_miss_drops, 100);
}
