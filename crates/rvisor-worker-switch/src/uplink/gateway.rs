//! The gateway thread of [`super::HostSocketUplink`].
//!
//! Per sandbox it keeps a `NetStack` whose one listener accepts any destination. A sandbox's
//! SYN is held while a host socket connects to the address it dialled; only when that succeeds
//! does the stack see the SYN and complete the handshake, so a destination that is refused here,
//! refuses the connection, is unreachable, or does not answer within the connect timeout is a
//! reset to the sandbox (`ECONNREFUSED`, the last after the timeout), never an accepted
//! connection. Bytes are then copied
//! between the stack socket and the host socket, each side read only while the other has room.
//! UDP needs no stack: one host socket per sandbox source port.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use mio::net::{TcpStream, UdpSocket};
use mio::{Events, Interest, Poll, Token};
use rvisor_kernel_net::abi::{
    AF_INET, DeferredActions, IPPROTO_TCP, SOL_SOCKET, SandboxEpoch, WaitToken,
};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_PRIVATE_PREFIX, JobId as NetJobId, SandboxNetworkIdentity,
};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::nic::{
    ChecksumMode, NIC_FLAG_GSO, NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NicFrameMeta, TxFrameSink,
};
use rvisor_protocol::{JobId, TenantId};

use super::admission::Admission;
use super::{Counters, HostUplinkConfig, Msg, Shared, WAKER, current_thread_id, descriptor_budget};
use crate::address::{
    TransportMeta, build_ipv4_tcp_packet, build_ipv4_udp_packet, parse_ip_packet_with_gso,
    tcp_flags,
};
use crate::nic::{NicFrame, NicFrameFlags, VirtNicFrameHeader};
use crate::switch::{EgressReturn, ReturnError};

/// Local address of every gateway stack. It never appears on the wire: the stack only answers
/// from the addresses sandboxes dial.
const GATEWAY_IPV4: Ipv4Addr = Ipv4Addr::new(192, 0, 0, 8);

/// Bytes one flow may move per direction before the next flow gets its turn.
const FLOW_BUDGET: usize = 256 << 10;
const CHUNK: usize = 64 << 10;
const UDP_DATAGRAMS_PER_TURN: usize = 64;
/// Destinations one UDP socket remembers; replies from any other source are dropped.
const UDP_PEERS: usize = 32;
const SWEEP_INTERVAL: Duration = Duration::from_secs(5);
/// How soon a full sandbox NIC is offered its frames again when nothing else wakes the loop,
/// doubling up to the maximum while it stays full.
const NIC_FULL_RETRY: Duration = Duration::from_millis(1);
const NIC_FULL_RETRY_MAX: Duration = Duration::from_millis(64);

const EAGAIN: i32 = 11;
const EINPROGRESS: i32 = 115;
/// The least host socket buffer set: no configured value, 0 included, leaves autotuning on.
const MIN_HOST_SOCKET_BUFFER: usize = 4 << 10;
const TCP_NODELAY: i32 = 1;
const TCP_INFO: i32 = 11;
const SO_LINGER: i32 = 13;

/// `(source as the switch sees it, destination the sandbox dialled)`.
type FlowKey = (SocketAddrV4, SocketAddrV4);

#[derive(Copy, Clone)]
enum FlowId {
    Tcp(FlowKey),
    Udp(SocketAddrV4),
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Phase {
    /// The host socket is connecting; the sandbox's SYN is held.
    Connecting,
    /// The stack has the SYN and is finishing the handshake with the sandbox.
    Accepting,
    Open,
}

struct TcpFlow {
    host: TcpStream,
    /// The admitted address the host socket was asked to connect to.
    target: SocketAddr,
    /// When the flow is reset if it is not open yet.
    connect_deadline: Instant,
    token: Token,
    phase: Phase,
    syn: Option<NicFrame>,
    syn_seq: u32,
    conn: Option<TcpSocketId>,
    host_readable: bool,
    host_writable: bool,
    to_host: Vec<u8>,
    to_sandbox: Vec<u8>,
    sandbox_eof: bool,
    host_eof: bool,
    host_write_shut: bool,
    sandbox_write_shut: bool,
    queued: bool,
}

struct UdpFlow {
    sock: UdpSocket,
    token: Token,
    /// `(dialled, connected)` per destination this source has sent to.
    peers: VecDeque<(SocketAddrV4, SocketAddr)>,
    last_active: Instant,
}

struct Sandbox {
    stack: NetStack,
    listener: TcpSocketId,
    tcp: HashMap<FlowKey, TcpFlow>,
    waits: HashMap<WaitToken, FlowKey>,
    udp: HashMap<SocketAddrV4, UdpFlow>,
    /// Set from every frame the switch hands over for this sandbox.
    tenant: TenantId,
    touched: bool,
    /// This sandbox's flows waiting for a turn; the sandbox is on the gateway's `ready` while
    /// `scheduled`.
    ready: VecDeque<FlowKey>,
    scheduled: bool,
}

enum Turn {
    Idle,
    More,
    Close {
        reset_sandbox: bool,
        reset_host: bool,
    },
}

pub(super) struct Gateway {
    config: HostUplinkConfig,
    admission: Admission,
    shared: Arc<Shared>,
    ret: Weak<dyn EgressReturn>,
    poll: Poll,
    epoch: Instant,
    sandboxes: HashMap<JobId, Sandbox>,
    tokens: HashMap<Token, (JobId, FlowId)>,
    next_token: usize,
    flows: usize,
    /// Sandboxes with flows waiting for a turn, served one flow each in rotation.
    ready: VecDeque<JobId>,
    touched: Vec<JobId>,
    connect_deadlines: BinaryHeap<Reverse<(Instant, u16, u64, FlowKey)>>,
    next_sweep: Option<Instant>,
    /// A sandbox's NIC was full at the last flush: when to offer its frames again.
    nic_full_retry: Option<Duration>,
    scratch: Vec<u8>,
    /// Frames from sandboxes for their stacks, fed in one batch per sandbox and pass.
    rx_batch: Vec<(JobId, NicFrame)>,
    /// Sandboxes the switch no longer delivers to (unregistered, lease expired), to drop.
    gone: Vec<JobId>,
}

impl Gateway {
    pub(super) fn new(
        mut config: HostUplinkConfig,
        shared: Arc<Shared>,
        ret: Weak<dyn EgressReturn>,
        poll: Poll,
    ) -> Self {
        if let Some(budget) = descriptor_budget() {
            config.max_flows = config.max_flows.min(budget);
        }
        shared
            .counters
            .max_flows
            .store(config.max_flows as u64, Ordering::Relaxed);
        shared.counters.running.store(true, Ordering::Release);
        let admission = Admission {
            allow: config.allow.clone(),
            deny: config.deny.clone(),
            redirects: config.redirects.clone(),
        };
        Self {
            config,
            admission,
            shared,
            ret,
            poll,
            epoch: Instant::now(),
            sandboxes: HashMap::new(),
            tokens: HashMap::new(),
            next_token: WAKER.0 + 1,
            flows: 0,
            ready: VecDeque::new(),
            touched: Vec::new(),
            connect_deadlines: BinaryHeap::new(),
            next_sweep: None,
            nic_full_retry: None,
            scratch: vec![0u8; CHUNK],
            rx_batch: Vec::new(),
            gone: Vec::new(),
        }
    }

    pub(super) fn run(mut self) {
        struct Running<'a>(&'a AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let shared = Arc::clone(&self.shared);
        let _running = Running(&shared.counters.running);
        self.shared
            .counters
            .thread_id
            .store(current_thread_id(), Ordering::Relaxed);
        let mut events = Events::with_capacity(256);
        while !self.shared.stop.load(Ordering::Acquire) && self.ret.strong_count() > 0 {
            let timeout = self.next_timeout();
            if let Err(e) = self.poll.poll(&mut events, timeout)
                && e.kind() != ErrorKind::Interrupted
            {
                return;
            }
            self.count(|c| &c.loop_passes);
            let now = Instant::now();
            self.drain_inbox(now);
            for ev in &events {
                if ev.token() != WAKER {
                    self.on_host_event(ev, now);
                }
            }
            self.run_timers(now);
            self.accept_all();
            for _ in 0..self.ready.len() {
                let Some(job) = self.ready.pop_front() else {
                    break;
                };
                let Some(key) = self
                    .sandboxes
                    .get_mut(&job)
                    .and_then(|sb| sb.ready.pop_front())
                else {
                    if let Some(sb) = self.sandboxes.get_mut(&job) {
                        sb.scheduled = false;
                    }
                    continue;
                };
                self.turn(job, key);
                if let Some(sb) = self.sandboxes.get_mut(&job) {
                    if sb.ready.is_empty() {
                        sb.scheduled = false;
                    } else {
                        self.ready.push_back(job);
                    }
                }
            }
            self.flush();
        }
    }

    fn now_us(&self) -> u64 {
        1_000_000 + self.epoch.elapsed().as_micros() as u64
    }

    fn counters(&self) -> &Counters {
        &self.shared.counters
    }

    fn next_timeout(&self) -> Option<Duration> {
        if !self.ready.is_empty() {
            return Some(Duration::ZERO);
        }
        let now = Instant::now();
        let mut deadline = self.next_sweep;
        let mut sooner = |t: Instant| deadline = Some(deadline.map_or(t, |d| d.min(t)));
        if let Some(retry) = self.nic_full_retry {
            sooner(now + retry);
        }
        if let Some(Reverse((t, ..))) = self.connect_deadlines.peek() {
            sooner(*t);
        }
        let now_us = self.now_us();
        for sb in self.sandboxes.values() {
            if let Some(us) = sb.stack.next_timer_deadline_us() {
                sooner(now + Duration::from_micros(us.saturating_sub(now_us)));
            }
        }
        deadline.map(|d| d.saturating_duration_since(now))
    }

    // ------------------------------------------------------------------------
    // Frames from sandboxes
    // ------------------------------------------------------------------------

    fn drain_inbox(&mut self, now: Instant) {
        let msgs = {
            let mut inbox = self.shared.inbox.lock().unwrap();
            inbox.queued_bytes.clear();
            std::mem::take(&mut inbox.msgs)
        };
        for msg in msgs {
            match msg {
                Msg::Frame(job, tenant, frame) => {
                    self.sandbox(job).tenant = tenant;
                    self.on_frame(job, frame, now);
                }
                Msg::Removed(job) => {
                    self.feed_stacks();
                    self.remove_sandbox(job);
                }
            }
        }
        self.feed_stacks();
    }

    fn on_frame(&mut self, job: JobId, frame: NicFrame, now: Instant) {
        let gso = frame.header.flags.is_gso() || frame.header.gso_mss > 0;
        let parsed = parse_ip_packet_with_gso(&frame.payload, gso);
        let Some((parsed, src, dst)) = parsed.and_then(|p| match (p.src_ip, p.dst_ip) {
            (IpAddr::V4(src), IpAddr::V4(dst)) => Some((p, src, dst)),
            _ => None,
        }) else {
            self.count(|c| &c.unsupported_frames);
            return;
        };
        let fragment = parsed.is_non_first_fragment || frame.payload[6] & 0x20 != 0;
        match parsed.transport {
            TransportMeta::Tcp {
                src_port,
                dst_port,
                seq,
                flags,
                ..
            } if !fragment => {
                let key = (
                    SocketAddrV4::new(src, src_port),
                    SocketAddrV4::new(dst, dst_port),
                );
                // The stack takes any SYN without ACK as a passive open; only `connect_turn`
                // may hand it one, so every other SYN without ACK is dropped here.
                if flags & (tcp_flags::SYN | tcp_flags::ACK) == tcp_flags::SYN
                    && flags & (tcp_flags::FIN | tcp_flags::RST) != 0
                {
                    return self.count(|c| &c.unsupported_frames);
                }
                if flags & (tcp_flags::SYN | tcp_flags::ACK) == tcp_flags::SYN {
                    let flow = self
                        .sandboxes
                        .get_mut(&job)
                        .and_then(|sb| sb.tcp.get_mut(&key));
                    match flow {
                        None => return self.open_tcp(job, key, seq, frame, now),
                        Some(flow) if flow.phase == Phase::Connecting => {
                            flow.syn = Some(frame);
                            flow.syn_seq = seq;
                            return;
                        }
                        Some(_) => {}
                    }
                }
                self.rx_batch.push((job, frame));
            }
            TransportMeta::Udp {
                src_port,
                dst_port,
                payload_offset,
                payload_len,
            } if !fragment => {
                let payload = &frame.payload[payload_offset..payload_offset + payload_len];
                self.on_udp(
                    job,
                    SocketAddrV4::new(src, src_port),
                    SocketAddrV4::new(dst, dst_port),
                    payload,
                    now,
                );
            }
            _ => self.count(|c| &c.unsupported_frames),
        }
    }

    fn sandbox(&mut self, job: JobId) -> &mut Sandbox {
        self.sandboxes.entry(job).or_insert_with(|| {
            self.shared
                .counters
                .sandboxes
                .fetch_add(1, Ordering::Relaxed);
            self.next_sweep
                .get_or_insert(Instant::now() + SWEEP_INTERVAL);
            let identity = SandboxNetworkIdentity::new(
                NetJobId::new(job.shard, job.sequence),
                DEFAULT_PRIVATE_PREFIX,
                DEFAULT_CONTROL_PREFIX,
                GATEWAY_IPV4,
                SandboxEpoch::INITIAL,
            );
            let stack = NetStack::new(identity, 1, stack_config(self.config.stack_send_buffer));
            let listener = stack.tcp_socket(AF_INET).expect("gateway listener socket");
            stack
                .tcp_listen_any_destination(listener, u32::MAX)
                .expect("gateway listener");
            Sandbox {
                stack,
                listener,
                tcp: HashMap::new(),
                waits: HashMap::new(),
                udp: HashMap::new(),
                tenant: 0,
                touched: false,
                ready: VecDeque::new(),
                scheduled: false,
            }
        })
    }

    fn touch(&mut self, job: JobId) {
        if let Some(sb) = self.sandboxes.get_mut(&job)
            && !sb.touched
        {
            sb.touched = true;
            self.touched.push(job);
        }
    }

    /// Hand the frames batched since the last call to their sandboxes' stacks, one batch each.
    fn feed_stacks(&mut self) {
        let mut batch = std::mem::take(&mut self.rx_batch);
        batch.sort_by_key(|(job, _)| (job.shard, job.sequence));
        let now_us = self.now_us();
        for group in batch.chunk_by(|a, b| a.0 == b.0) {
            let job = group[0].0;
            let frames: Vec<(NicFrameMeta, &[u8])> = group
                .iter()
                .map(|(_, frame)| {
                    let mut flags = NIC_FLAG_RX_CSUM;
                    if frame.header.flags.is_gso() || frame.header.gso_mss > 0 {
                        flags |= NIC_FLAG_GSO;
                    }
                    let len = frame.payload.len() as u32;
                    (
                        NicFrameMeta::new(flags, frame.header.gso_mss, len),
                        &frame.payload[..],
                    )
                })
                .collect();
            let (_, actions) = self.sandbox(job).stack.process_rx_batch(&frames, now_us);
            self.after_stack(job, actions);
        }
        batch.clear();
        self.rx_batch = batch;
    }

    /// Queue the flows `actions` woke and mark the stack as having output.
    fn after_stack(&mut self, job: JobId, actions: DeferredActions) {
        self.touch(job);
        let Some(sb) = self.sandboxes.get_mut(&job) else {
            return;
        };
        for wake in &actions.wakes {
            if let Some(&key) = sb.waits.get(&wake.token)
                && let Some(flow) = sb.tcp.get_mut(&key)
                && !flow.queued
            {
                flow.queued = true;
                sb.ready.push_back(key);
                if !sb.scheduled {
                    sb.scheduled = true;
                    self.ready.push_back(job);
                }
            }
        }
    }

    fn schedule(&mut self, job: JobId, key: FlowKey) {
        let Some(sb) = self.sandboxes.get_mut(&job) else {
            return;
        };
        if let Some(flow) = sb.tcp.get_mut(&key)
            && !flow.queued
        {
            flow.queued = true;
            sb.ready.push_back(key);
            if !sb.scheduled {
                sb.scheduled = true;
                self.ready.push_back(job);
            }
        }
    }

    fn count(&self, counter: impl Fn(&Counters) -> &AtomicU64) {
        counter(self.counters()).fetch_add(1, Ordering::Relaxed);
    }

    /// Deliver a frame built outside a stack. Nothing retransmits it, so a full NIC drops it.
    fn deliver(&mut self, job: JobId, frame: NicFrame) {
        if let Some(ret) = self.ret.upgrade()
            && let Err(ReturnError::Gone) = ret.deliver(job, frame)
        {
            self.gone.push(job);
        }
    }

    fn next_token(&mut self) -> Token {
        self.next_token += 1;
        Token(self.next_token)
    }

    /// Current flow holdings for `job` and its tenant, for [`admits`].
    fn holdings(&self, job: JobId, udp: bool) -> Option<Holdings> {
        let sb = self.sandboxes.get(&job)?;
        let mut tenants = HashSet::new();
        let mut tenant_held = 0;
        for other in self.sandboxes.values() {
            tenants.insert(other.tenant);
            if other.tenant == sb.tenant {
                tenant_held += other.tcp.len() + other.udp.len();
            }
        }
        Some(Holdings {
            total: self.flows,
            tenant: tenant_held,
            tenants: tenants.len(),
            sandbox: sb.tcp.len() + sb.udp.len(),
            sandbox_udp: if udp { Some(sb.udp.len()) } else { None },
        })
    }

    /// Whether `job` may open one more flow, under [`admits`] with its tenant's holdings.
    fn has_room(&self, job: JobId, udp: bool) -> bool {
        self.holdings(job, udp)
            .is_some_and(|h| admits(&self.config, h))
    }

    // ------------------------------------------------------------------------
    // TCP
    // ------------------------------------------------------------------------

    fn open_tcp(&mut self, job: JobId, key: FlowKey, seq: u32, syn: NicFrame, now: Instant) {
        let target = match self.admission.resolve(IpAddr::V4(*key.1.ip())) {
            Ok(target) => SocketAddr::new(target, key.1.port()),
            Err(_) => {
                self.count(|c| &c.refused_destination);
                return self.reset_syn(job, key, seq);
            }
        };
        if !self.has_room(job, false) {
            self.count(|c| &c.refused_capacity);
            return self.reset_syn(job, key, seq);
        }
        let token = self.next_token();
        let buffers = (self.config.host_recv_buffer, self.config.host_send_buffer);
        let host = connect_bounded(target, buffers).and_then(|mut host| {
            let interest = Interest::READABLE | Interest::WRITABLE;
            self.poll.registry().register(&mut host, token, interest)?;
            Ok(host)
        });
        let host = match host {
            Ok(host) => host,
            Err(e) => {
                if e.raw_os_error().is_some_and(is_descriptor_exhaustion) {
                    self.count(|c| &c.refused_capacity);
                } else {
                    self.count(|c| &c.connect_failed);
                }
                return self.reset_syn(job, key, seq);
            }
        };
        self.tokens.insert(token, (job, FlowId::Tcp(key)));
        self.flows += 1;
        self.count(|c| &c.tcp_opened);
        self.counters().tcp_open.fetch_add(1, Ordering::Relaxed);
        let deadline = now + self.config.connect_timeout;
        self.connect_deadlines
            .push(Reverse((deadline, job.shard, job.sequence, key)));
        self.sandbox(job).tcp.insert(
            key,
            TcpFlow {
                host,
                target,
                connect_deadline: deadline,
                token,
                phase: Phase::Connecting,
                syn: Some(syn),
                syn_seq: seq,
                conn: None,
                host_readable: false,
                host_writable: false,
                to_host: Vec::new(),
                to_sandbox: Vec::new(),
                sandbox_eof: false,
                host_eof: false,
                host_write_shut: false,
                sandbox_write_shut: false,
                queued: false,
            },
        );
    }

    /// Answer the SYN of `key` with a reset, as a closed port would.
    fn reset_syn(&mut self, job: JobId, key: FlowKey, syn_seq: u32) {
        let (src, dst) = key;
        let rst = build_ipv4_tcp_packet(
            *dst.ip(),
            *src.ip(),
            dst.port(),
            src.port(),
            0,
            syn_seq.wrapping_add(1),
            tcp_flags::RST | tcp_flags::ACK,
            0,
            &[],
        );
        self.deliver(job, NicFrame::new_ip(rst));
    }

    fn on_host_event(&mut self, ev: &mio::event::Event, now: Instant) {
        let Some(&(job, id)) = self.tokens.get(&ev.token()) else {
            return;
        };
        match id {
            FlowId::Udp(src) => self.udp_readable(job, src, now),
            FlowId::Tcp(key) => {
                let Some(flow) = self
                    .sandboxes
                    .get_mut(&job)
                    .and_then(|sb| sb.tcp.get_mut(&key))
                else {
                    return;
                };
                flow.host_readable |= ev.is_readable() || ev.is_read_closed() || ev.is_error();
                flow.host_writable |= ev.is_writable() || ev.is_write_closed() || ev.is_error();
                self.schedule(job, key);
            }
        }
    }

    /// Take the connections the stacks that saw input finished handshakes for, and pair each
    /// with its flow.
    fn accept_all(&mut self) {
        let now_us = self.now_us();
        for i in 0..self.touched.len() {
            let job = self.touched[i];
            let Some(sb) = self.sandboxes.get_mut(&job) else {
                continue;
            };
            while let Ok((conn, peer)) = sb.stack.tcp_accept(sb.listener) {
                let key = sb.stack.tcp_getsockname(conn).ok().and_then(|local| {
                    Some((
                        v4(peer.ip.to_v4()?, peer.port),
                        v4(local.ip.to_v4()?, local.port),
                    ))
                });
                let flow = key
                    .and_then(|key| sb.tcp.get_mut(&key).map(|flow| (key, flow)))
                    .filter(|(_, flow)| flow.phase == Phase::Accepting);
                let Some((key, flow)) = flow else {
                    abort_conn(&sb.stack, conn, now_us);
                    continue;
                };
                let one = 1i32.to_ne_bytes();
                let _ = sb
                    .stack
                    .tcp_setsockopt(conn, IPPROTO_TCP, TCP_NODELAY, &one, now_us);
                flow.conn = Some(conn);
                flow.phase = Phase::Open;
                flow.host_readable = true;
                flow.host_writable = true;
                sb.waits.insert(conn.wait_token(), key);
                if !flow.queued {
                    flow.queued = true;
                    sb.ready.push_back(key);
                    if !sb.scheduled {
                        sb.scheduled = true;
                        self.ready.push_back(job);
                    }
                }
            }
        }
    }

    /// Give one flow its turn, then close it or queue it again as the turn asks.
    fn turn(&mut self, job: JobId, key: FlowKey) {
        let now_us = self.now_us();
        let Some(sb) = self.sandboxes.get_mut(&job) else {
            return;
        };
        let Some(flow) = sb.tcp.get_mut(&key) else {
            return;
        };
        flow.queued = false;
        let (turn, actions) = match flow.phase {
            Phase::Connecting => (connect_turn(sb, key, now_us), DeferredActions::new()),
            Phase::Accepting => (Turn::Idle, DeferredActions::new()),
            Phase::Open => {
                let mut actions = DeferredActions::new();
                let turn = relay_turn(
                    &sb.stack,
                    flow,
                    &mut self.scratch,
                    &self.shared.counters,
                    now_us,
                    &mut actions,
                );
                (turn, actions)
            }
        };
        self.after_stack(job, actions);
        match turn {
            Turn::Idle => {}
            Turn::More => self.schedule(job, key),
            Turn::Close {
                reset_sandbox,
                reset_host,
            } => self.close_tcp(job, key, reset_sandbox, reset_host),
        }
    }

    fn close_tcp(&mut self, job: JobId, key: FlowKey, reset_sandbox: bool, reset_host: bool) {
        let now_us = self.now_us();
        let Some(sb) = self.sandboxes.get_mut(&job) else {
            return;
        };
        let Some(mut flow) = sb.tcp.remove(&key) else {
            return;
        };
        let syn_seq = flow.syn_seq;
        match flow.conn {
            Some(conn) => {
                sb.waits.remove(&conn.wait_token());
                if reset_sandbox {
                    abort_conn(&sb.stack, conn, now_us);
                } else {
                    let _ = sb.stack.tcp_close(conn, now_us);
                }
            }
            None => {
                if flow.phase == Phase::Connecting {
                    self.count(|c| &c.connect_failed);
                }
                // While `Accepting` the stack holds the handshake; with the flow gone,
                // `accept_all` resets it with the right sequence numbers once it completes.
                if reset_sandbox && flow.phase == Phase::Connecting {
                    self.reset_syn(job, key, syn_seq);
                }
            }
        }
        if reset_host {
            let _ = socket2::SockRef::from(&flow.host).set_linger(Some(Duration::ZERO));
        }
        let _ = self.poll.registry().deregister(&mut flow.host);
        self.tokens.remove(&flow.token);
        self.flows -= 1;
        self.counters().tcp_open.fetch_sub(1, Ordering::Relaxed);
        self.touch(job);
    }

    // ------------------------------------------------------------------------
    // UDP
    // ------------------------------------------------------------------------

    fn on_udp(
        &mut self,
        job: JobId,
        src: SocketAddrV4,
        dst: SocketAddrV4,
        payload: &[u8],
        now: Instant,
    ) {
        let known = self
            .sandboxes
            .get(&job)
            .is_some_and(|sb| sb.udp.contains_key(&src));
        let target = if !known {
            // Check destination and capacity admission BEFORE evicting any existing UDP socket.
            let target = match self.admission.resolve(IpAddr::V4(*dst.ip())) {
                Ok(ip) => SocketAddr::new(ip, dst.port()),
                Err(_) => return self.count(|c| &c.refused_destination),
            };
            if self.config.max_udp_per_sandbox == 0 {
                return self.count(|c| &c.refused_capacity);
            }
            let Some(mut h) = self.holdings(job, true) else {
                return;
            };
            let at_udp_cap = h
                .sandbox_udp
                .is_some_and(|n| n >= self.config.max_udp_per_sandbox);
            if at_udp_cap {
                // Evicting the sandbox's idlest UDP socket frees one slot for this sandbox/tenant.
                h.total = h.total.saturating_sub(1);
                h.tenant = h.tenant.saturating_sub(1);
                h.sandbox = h.sandbox.saturating_sub(1);
                if let Some(n) = &mut h.sandbox_udp {
                    *n = n.saturating_sub(1);
                }
            }
            if !admits(&self.config, h) {
                return self.count(|c| &c.refused_capacity);
            }
            if at_udp_cap {
                self.evict_idlest_udp(job);
            }
            let token = self.next_token();
            let sock = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).and_then(
                |mut sock| {
                    self.poll
                        .registry()
                        .register(&mut sock, token, Interest::READABLE)?;
                    Ok(sock)
                },
            );
            let Ok(sock) = sock else {
                return self.count(|c| &c.refused_capacity);
            };
            self.tokens.insert(token, (job, FlowId::Udp(src)));
            self.flows += 1;
            self.count(|c| &c.udp_opened);
            self.counters().udp_open.fetch_add(1, Ordering::Relaxed);
            self.sandbox(job).udp.insert(
                src,
                UdpFlow {
                    sock,
                    token,
                    peers: VecDeque::from([(dst, target)]),
                    last_active: now,
                },
            );
            Some(target)
        } else {
            None
        };
        let admission = &self.admission;
        let flow = self
            .sandboxes
            .get_mut(&job)
            .and_then(|sb| sb.udp.get_mut(&src))
            .unwrap();
        let target = match target {
            Some(t) => t,
            None => match flow.peers.iter().find(|(dialled, _)| *dialled == dst) {
                Some(&(_, target)) => target,
                None => match admission.resolve(IpAddr::V4(*dst.ip())) {
                    Ok(ip) => {
                        let target = SocketAddr::new(ip, dst.port());
                        if flow.peers.len() == UDP_PEERS {
                            flow.peers.pop_front();
                        }
                        flow.peers.push_back((dst, target));
                        target
                    }
                    Err(_) => return self.count(|c| &c.refused_destination),
                },
            },
        };
        flow.last_active = now;
        if flow.sock.send_to(payload, target).is_ok() {
            self.counters()
                .bytes_to_host
                .fetch_add(payload.len() as u64, Ordering::Relaxed);
        }
    }

    fn udp_readable(&mut self, job: JobId, src: SocketAddrV4, now: Instant) {
        let Some(flow) = self
            .sandboxes
            .get_mut(&job)
            .and_then(|sb| sb.udp.get_mut(&src))
        else {
            return;
        };
        let mut replies = Vec::new();
        let mut reads = 0;
        for _ in 0..UDP_DATAGRAMS_PER_TURN {
            let Ok((n, from)) = flow.sock.recv_from(&mut self.scratch) else {
                break;
            };
            reads += 1;
            if let Some(&(dialled, _)) = flow.peers.iter().find(|(_, target)| *target == from) {
                flow.last_active = now;
                replies.push(build_ipv4_udp_packet(
                    *dialled.ip(),
                    *src.ip(),
                    dialled.port(),
                    src.port(),
                    &self.scratch[..n],
                ));
                self.shared
                    .counters
                    .bytes_to_sandbox
                    .fetch_add(n as u64, Ordering::Relaxed);
            }
        }
        if reads == UDP_DATAGRAMS_PER_TURN {
            // Edge-triggered: ask for the readiness again instead of draining one socket dry.
            let (token, registry) = (flow.token, self.poll.registry());
            let _ = registry.reregister(&mut flow.sock, token, Interest::READABLE);
        }
        for reply in replies {
            self.deliver(job, NicFrame::new_ip(reply));
        }
    }

    // ------------------------------------------------------------------------
    // Timers, output, teardown
    // ------------------------------------------------------------------------

    fn run_timers(&mut self, now: Instant) {
        let now_us = self.now_us();
        let due: Vec<JobId> = self
            .sandboxes
            .iter()
            .filter(|(_, sb)| {
                sb.stack
                    .next_timer_deadline_us()
                    .is_some_and(|us| us <= now_us)
            })
            .map(|(&job, _)| job)
            .collect();
        for job in due {
            let actions = self.sandboxes[&job].stack.poll_timers(now_us);
            self.after_stack(job, actions);
        }

        while let Some(&Reverse((deadline, shard, sequence, key))) = self.connect_deadlines.peek() {
            if deadline > now {
                break;
            }
            self.connect_deadlines.pop();
            let job = JobId { shard, sequence };
            let pending = self
                .sandboxes
                .get(&job)
                .and_then(|sb| sb.tcp.get(&key))
                .is_some_and(|flow| flow.phase != Phase::Open && flow.connect_deadline <= now);
            if pending {
                self.close_tcp(job, key, true, true);
            }
        }

        if self.next_sweep.is_some_and(|t| t <= now) {
            self.sweep(now);
        }
    }

    /// Close idle UDP sockets and drop the stacks of sandboxes that hold nothing.
    /// Close the UDP socket of `job` that has been idle longest, to make room for a new source
    /// port: a guest that takes a fresh port per request keeps working at its cap.
    fn evict_idlest_udp(&mut self, job: JobId) {
        let Some(sb) = self.sandboxes.get_mut(&job) else {
            return;
        };
        let Some(&src) = sb
            .udp
            .iter()
            .min_by_key(|(_, f)| f.last_active)
            .map(|(k, _)| k)
        else {
            return;
        };
        let mut flow = sb.udp.remove(&src).unwrap();
        let _ = self.poll.registry().deregister(&mut flow.sock);
        self.tokens.remove(&flow.token);
        self.flows -= 1;
        self.counters().udp_open.fetch_sub(1, Ordering::Relaxed);
        self.count(|c| &c.udp_evicted);
    }

    fn sweep(&mut self, now: Instant) {
        let idle = self.config.udp_idle_timeout;
        let mut closed = 0usize;
        let registry = self.poll.registry();
        let tokens = &mut self.tokens;
        self.sandboxes.retain(|_, sb| {
            sb.udp.retain(|_, flow| {
                let keep = now.duration_since(flow.last_active) < idle;
                if !keep {
                    let _ = registry.deregister(&mut flow.sock);
                    tokens.remove(&flow.token);
                    closed += 1;
                }
                keep
            });
            !sb.tcp.is_empty()
                || !sb.udp.is_empty()
                || sb.touched
                || sb.stack.tcp_engine().total_live_connections() > 0
        });
        self.flows -= closed;
        let c = self.counters();
        c.udp_open.fetch_sub(closed as u64, Ordering::Relaxed);
        c.sandboxes
            .store(self.sandboxes.len() as u64, Ordering::Relaxed);
        self.next_sweep = (!self.sandboxes.is_empty()).then(|| now + SWEEP_INTERVAL);
    }

    /// Send what the touched stacks produced to their sandboxes.
    fn flush(&mut self) {
        let now_us = self.now_us();
        let mut nic_full = false;
        for job in std::mem::take(&mut self.touched) {
            let Some(sb) = self.sandboxes.get_mut(&job) else {
                continue;
            };
            sb.touched = false;
            let mut sink = ReturnSink {
                job,
                ret: self.ret.upgrade(),
                nic_full: false,
                gone: false,
            };
            let (_, actions) = sb.stack.drain_tx_batch(&mut sink, now_us);
            if sink.gone {
                self.gone.push(job);
            }
            if sink.nic_full {
                // The stack keeps what the NIC did not take; offer it again shortly.
                nic_full = true;
                self.count(|c| &c.nic_full);
                self.touch(job);
            }
            if !actions.is_empty() {
                self.after_stack(job, actions);
            }
        }
        self.nic_full_retry = nic_full.then(|| {
            self.nic_full_retry
                .map_or(NIC_FULL_RETRY, |d| (d * 2).min(NIC_FULL_RETRY_MAX))
        });
        for job in std::mem::take(&mut self.gone) {
            self.remove_sandbox(job);
        }
    }

    fn remove_sandbox(&mut self, job: JobId) {
        let Some(mut sb) = self.sandboxes.remove(&job) else {
            return;
        };
        let registry = self.poll.registry();
        for flow in sb.tcp.values_mut() {
            let _ = socket2::SockRef::from(&flow.host).set_linger(Some(Duration::ZERO));
            let _ = registry.deregister(&mut flow.host);
            self.tokens.remove(&flow.token);
        }
        for flow in sb.udp.values_mut() {
            let _ = registry.deregister(&mut flow.sock);
            self.tokens.remove(&flow.token);
        }
        self.flows -= sb.tcp.len() + sb.udp.len();
        let c = self.counters();
        c.tcp_open.fetch_sub(sb.tcp.len() as u64, Ordering::Relaxed);
        c.udp_open.fetch_sub(sb.udp.len() as u64, Ordering::Relaxed);
        c.sandboxes.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A non-blocking connect from a socket whose kernel buffers are fixed at `(recv, send)` (at
/// least [`MIN_HOST_SOCKET_BUFFER`]), so a sandbox that stops reading (or a server that does)
/// pins no more kernel memory than that per flow; fixing them also turns off autotuning.
fn connect_bounded(target: SocketAddr, (recv, send): (usize, usize)) -> std::io::Result<TcpStream> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(
        Domain::for_address(target),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    sock.set_nonblocking(true)?;
    sock.set_recv_buffer_size(recv.max(MIN_HOST_SOCKET_BUFFER))?;
    sock.set_send_buffer_size(send.max(MIN_HOST_SOCKET_BUFFER))?;
    match sock.connect(&target.into()) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(EINPROGRESS) => {}
        Err(e) => return Err(e),
    }
    Ok(TcpStream::from_std(sock.into()))
}

/// Flows held when one more is asked for.
#[derive(Copy, Clone, Debug)]
struct Holdings {
    total: usize,
    /// By the asking sandbox's tenant, over all its sandboxes here.
    tenant: usize,
    /// Tenants with a sandbox here.
    tenants: usize,
    sandbox: usize,
    /// The sandbox's UDP sockets, when the new flow is UDP.
    sandbox_udp: Option<usize>,
}

/// The flow budget: the total, a cap per sandbox (and on its UDP sockets) inside a cap per
/// tenant of at most half the total, past three quarters of the total a fair share (a tenant
/// holding a quarter of an even split among the tenants present gets no more), and past seven
/// eighths a small-tenant reserve: only tenants holding strictly fewer than `(max_flows / 64).max(1)`
/// flows (capped by `per_tenant`) may open flows in the final eighth, so heavy cooperating tenants
/// cannot starve a newcomer.
fn admits(config: &HostUplinkConfig, h: Holdings) -> bool {
    let max = config.max_flows;
    let per_tenant = config.max_flows_per_tenant.min(max / 2).max(1);
    let share = (max / (4 * h.tenants.max(1))).max(1);
    let small_cap = (max / 64).max(1).min(per_tenant);
    h.total < max
        && h.sandbox < config.max_flows_per_sandbox
        && h.sandbox_udp.is_none_or(|n| n < config.max_udp_per_sandbox)
        && h.tenant < per_tenant
        && !(h.total >= max - max / 4 && h.tenant >= share)
        && !(h.total >= max - max / 8 && h.tenant >= small_cap)
}

fn stack_config(send_buffer: usize) -> TcpConfig {
    let send_buffer = send_buffer.min(u32::MAX as usize) as u32;
    TcpConfig {
        checksum: ChecksumMode::Offloaded,
        gso_enabled: true,
        max_rcvbuf: 1 << 20,
        default_sndbuf: send_buffer,
        max_sndbuf: send_buffer.max(1 << 20),
        timewait_us: 1_000_000,
        ..TcpConfig::default()
    }
}

fn v4(ip: Ipv4Addr, port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(ip, port)
}

fn is_descriptor_exhaustion(errno: i32) -> bool {
    const ENFILE: i32 = 23;
    const EMFILE: i32 = 24;
    errno == ENFILE || errno == EMFILE
}

/// Close `conn` with a reset instead of a FIN.
fn abort_conn(stack: &NetStack, conn: TcpSocketId, now_us: u64) {
    let mut linger = [0u8; 8];
    linger[..4].copy_from_slice(&1i32.to_ne_bytes());
    let _ = stack.tcp_setsockopt(conn, SOL_SOCKET, SO_LINGER, &linger, now_us);
    let _ = stack.tcp_close(conn, now_us);
}

/// A connecting flow's turn: when the host socket has connected, let the stack see the SYN.
fn connect_turn(sb: &mut Sandbox, key: FlowKey, now_us: u64) -> Turn {
    let flow = sb.tcp.get_mut(&key).unwrap();
    if !flow.host_writable {
        return Turn::Idle;
    }
    let failed = Turn::Close {
        reset_sandbox: true,
        reset_host: false,
    };
    if !matches!(flow.host.take_error(), Ok(None)) {
        return failed;
    }
    match flow.host.peer_addr() {
        Ok(peer) if peer == flow.target => {}
        Err(e) if e.kind() == ErrorKind::NotConnected => {
            flow.host_writable = false;
            return Turn::Idle;
        }
        Ok(_) | Err(_) => return failed,
    }
    let _ = flow.host.set_nodelay(true);
    flow.phase = Phase::Accepting;
    flow.host_writable = false;
    if let Some(syn) = flow.syn.take() {
        let meta = NicFrameMeta::new(NIC_FLAG_RX_CSUM, 0, syn.payload.len() as u32);
        let _ = sb.stack.process_rx_batch(&[(meta, &syn.payload)], now_us);
    }
    Turn::Idle
}

/// An open flow's turn: copy up to [`FLOW_BUDGET`] bytes each way, reading a side only while
/// the other takes what was read, and pass on each side's end of stream.
fn relay_turn(
    stack: &NetStack,
    flow: &mut TcpFlow,
    scratch: &mut [u8],
    counters: &Counters,
    now_us: u64,
    actions: &mut DeferredActions,
) -> Turn {
    let conn = flow.conn.expect("open flow has a stack socket");
    counters.relay_turns.fetch_add(1, Ordering::Relaxed);
    let reset = |reset_sandbox, reset_host| Turn::Close {
        reset_sandbox,
        reset_host,
    };
    // Once a side has sent its FIN nothing reads it again, so look for its failure here.
    if flow.sandbox_eof && matches!(stack.tcp_state(conn), None | Some(TcpState::Closed)) {
        return reset(false, true);
    }
    if flow.host_eof && !matches!(flow.host.take_error(), Ok(None)) {
        return reset(true, false);
    }
    let mut more = false;

    let mut moved = 0usize;
    loop {
        if !flow.to_host.is_empty() {
            if !flow.host_writable {
                break;
            }
            match flow.host.write(&flow.to_host) {
                Ok(n) => {
                    flow.to_host.drain(..n);
                    counters
                        .bytes_to_host
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    flow.host_writable = false;
                    counters.host_write_full.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return reset(true, false),
            }
            continue;
        }
        if flow.sandbox_eof {
            break;
        }
        if moved >= FLOW_BUDGET {
            more = true;
            break;
        }
        match stack.tcp_recv(conn, scratch, false, now_us) {
            Ok((0, a)) => {
                actions.extend(a);
                flow.sandbox_eof = true;
            }
            Ok((n, a)) => {
                actions.extend(a);
                moved += n;
                flow.to_host.extend_from_slice(&scratch[..n]);
            }
            Err(e) if e.0 == EAGAIN => break,
            Err(_) => return reset(false, true),
        }
    }
    if flow.sandbox_eof && flow.to_host.is_empty() && !flow.host_write_shut {
        let _ = flow.host.shutdown(Shutdown::Write);
        flow.host_write_shut = true;
    }

    let mut moved = 0usize;
    loop {
        if !flow.to_sandbox.is_empty() {
            match stack.tcp_send(conn, &flow.to_sandbox, now_us) {
                Ok((0, a)) => {
                    actions.extend(a);
                    send_full(stack, conn, counters, now_us);
                    break;
                }
                Ok((n, a)) => {
                    actions.extend(a);
                    flow.to_sandbox.drain(..n);
                    counters
                        .bytes_to_sandbox
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) if e.0 == EAGAIN => {
                    send_full(stack, conn, counters, now_us);
                    break;
                }
                Err(_) => return reset(false, true),
            }
            continue;
        }
        if flow.host_eof || !flow.host_readable {
            break;
        }
        if moved >= FLOW_BUDGET {
            more = true;
            break;
        }
        match flow.host.read(scratch) {
            Ok(0) => flow.host_eof = true,
            Ok(n) => {
                moved += n;
                flow.to_sandbox.extend_from_slice(&scratch[..n]);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => flow.host_readable = false,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return reset(true, false),
        }
    }
    if flow.host_eof && flow.to_sandbox.is_empty() && !flow.sandbox_write_shut {
        if let Ok(a) = stack.tcp_shutdown(conn, false, true, now_us) {
            actions.extend(a);
        }
        flow.sandbox_write_shut = true;
    }

    if flow.host_write_shut && flow.sandbox_write_shut {
        reset(false, false)
    } else if more {
        Turn::More
    } else {
        Turn::Idle
    }
}

/// Count a turn that stopped on a full send buffer towards the sandbox, and keep that
/// connection's congestion state from `TCP_INFO` (Linux layout) as the latest sample.
fn send_full(stack: &NetStack, conn: TcpSocketId, counters: &Counters, now_us: u64) {
    counters.sandbox_send_full.fetch_add(1, Ordering::Relaxed);
    let mut info = [0u8; 104];
    if stack
        .tcp_getsockopt(conn, IPPROTO_TCP, TCP_INFO, &mut info, now_us)
        .is_ok()
    {
        let word = |off: usize| u32::from_le_bytes(info[off..off + 4].try_into().unwrap());
        let c = &counters.send_full_sample;
        c[0].store(word(80) as u64, Ordering::Relaxed);
        c[1].store(word(24) as u64, Ordering::Relaxed);
        c[2].store(word(68) as u64, Ordering::Relaxed);
        c[3].store(word(16) as u64, Ordering::Relaxed);
    }
}

/// Carries the frames a gateway stack emits back to the sandbox's NIC.
struct ReturnSink {
    job: JobId,
    ret: Option<Arc<dyn EgressReturn>>,
    nic_full: bool,
    gone: bool,
}

impl TxFrameSink for ReturnSink {
    fn emit_in_place<F>(&mut self, meta: NicFrameMeta, len: usize, writer: F) -> bool
    where
        F: FnOnce(&mut [u8]),
    {
        let Some(ret) = &self.ret else {
            return true;
        };
        let mut payload = vec![0u8; len];
        writer(&mut payload);
        let mut flags = NicFrameFlags::CSUM_RX_VERIFIED;
        if meta.has_flag(NIC_FLAG_TX_CSUM) {
            flags = flags.union(NicFrameFlags::CSUM_TX_PARTIAL);
        }
        let gso_mss = if meta.has_flag(NIC_FLAG_GSO) {
            flags = flags.union(NicFrameFlags::GSO_TCP_V4);
            meta.gso_mss
        } else {
            0
        };
        let header = VirtNicFrameHeader::new(flags, len as u32, gso_mss);
        match ret.deliver(self.job, NicFrame { header, payload }) {
            Ok(()) => {}
            Err(ReturnError::Full(_)) => self.nic_full = true,
            Err(ReturnError::Gone) => self.gone = true,
        }
        !self.nic_full
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tenant `t`'s sandboxes ask for flows in turn, each until refused; returns what each
    /// tenant ends up holding.
    fn grab(config: &HostUplinkConfig, sandboxes: &[usize]) -> Vec<usize> {
        let tenants = sandboxes.iter().max().map_or(0, |t| t + 1);
        let mut held = vec![0usize; tenants];
        let mut present = vec![false; tenants];
        for &t in sandboxes {
            present[t] = true;
            let mut sandbox = 0;
            loop {
                let total: usize = held.iter().sum();
                let h = Holdings {
                    total,
                    tenant: held[t],
                    tenants: present.iter().filter(|p| **p).count(),
                    sandbox,
                    sandbox_udp: None,
                };
                if !admits(config, h) {
                    break;
                }
                held[t] += 1;
                sandbox += 1;
            }
        }
        held
    }

    #[test]
    fn a_tenant_cannot_take_the_budget_whatever_its_sandbox_count() {
        for max_flows in [4096, 512] {
            let config = HostUplinkConfig {
                max_flows,
                ..HostUplinkConfig::default()
            };
            // Tenant 0 runs 34 sandboxes first (the reviewer's 12 + 22), then tenant 1 one.
            let mut order = vec![0; 34];
            order.push(1);
            let held = grab(&config, &order);
            assert!(held[0] <= max_flows / 2, "{max_flows}: {held:?}");
            assert!(
                held[1] >= 1,
                "{max_flows}: the second tenant is locked out: {held:?}"
            );
            // Seven sandboxes were enough under a per-sandbox share at 512.
            let held = grab(&config, &[0, 0, 0, 0, 0, 0, 0, 1]);
            assert!(
                held[0] <= max_flows / 2 && held[1] >= 1,
                "{max_flows}: {held:?}"
            );
        }
    }

    #[test]
    fn past_three_quarters_each_tenant_is_held_to_its_share() {
        let config = HostUplinkConfig {
            max_flows: 64,
            max_flows_per_sandbox: 64,
            ..HostUplinkConfig::default()
        };
        // Three tenants, one sandbox each: 32, then 16 to the three-quarter mark, then the
        // third gets its quarter of an even split.
        assert_eq!(grab(&config, &[0, 1, 2]), [32, 16, 5]);
    }

    #[test]
    fn seven_cooperating_tenants_cannot_starve_an_eighth_newcomer() {
        for max_flows in [64, 512, 4096] {
            let config = HostUplinkConfig {
                max_flows,
                max_flows_per_sandbox: max_flows,
                max_flows_per_tenant: max_flows,
                ..HostUplinkConfig::default()
            };
            // Seven tenants each grab sequentially, then an 8th newcomer arrives.
            let held = grab(&config, &[0, 1, 2, 3, 4, 5, 6, 7]);
            let small_cap = (max_flows / 64).max(1);
            assert!(
                held[7] >= small_cap,
                "max_flows={max_flows}: 8th newcomer got {} < {small_cap} ({held:?})",
                held[7]
            );

            // Even if 7 heavy tenants already hold 7/8 of max_flows, none of them can take
            // from the final eighth while an 8th newcomer still gets `small_cap` flows.
            let seven_eighths = max_flows - max_flows / 8;
            let heavy_each = seven_eighths / 7;
            assert!(
                !admits(
                    &config,
                    Holdings {
                        total: seven_eighths,
                        tenant: heavy_each,
                        tenants: 7,
                        sandbox: heavy_each,
                        sandbox_udp: None,
                    },
                ),
                "max_flows={max_flows}: heavy tenant admitted past 7/8"
            );
            assert!(
                admits(
                    &config,
                    Holdings {
                        total: seven_eighths,
                        tenant: 0,
                        tenants: 8,
                        sandbox: 0,
                        sandbox_udp: None,
                    },
                ),
                "max_flows={max_flows}: newcomer refused in final 1/8 reserve"
            );
        }
    }

    #[test]
    fn host_sockets_have_fixed_kernel_buffers_whatever_the_setting() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // Linux caps the value at `rmem_max`/`wmem_max`, doubles it, and stops autotuning a
        // buffer that was set.
        let max = |f: &str| -> usize {
            let v = std::fs::read_to_string(format!("/proc/sys/net/core/{f}")).unwrap();
            v.trim().parse().unwrap()
        };
        let defaults = HostUplinkConfig::default();
        let settings = [
            (defaults.host_recv_buffer, defaults.host_send_buffer),
            (0, 0),
            (64 << 10, 128 << 10),
        ];
        for (recv, send) in settings {
            let stream = connect_bounded(listener.local_addr().unwrap(), (recv, send)).unwrap();
            let sock = socket2::SockRef::from(&stream);
            let want = |v: usize, cap: &str| 2 * v.max(MIN_HOST_SOCKET_BUFFER).min(max(cap));
            assert_eq!(
                sock.recv_buffer_size().unwrap(),
                want(recv, "rmem_max"),
                "{recv}"
            );
            assert_eq!(
                sock.send_buffer_size().unwrap(),
                want(send, "wmem_max"),
                "{send}"
            );
        }
        assert_eq!(
            (defaults.host_recv_buffer, defaults.host_send_buffer),
            (256 << 10, 256 << 10)
        );
    }
}
