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
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use mio::{Events, Poll, Token};
use rvisor_kernel_net::abi::{AF_INET, DeferredActions, SandboxEpoch, WaitToken};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_PRIVATE_PREFIX, JobId as NetJobId, SandboxNetworkIdentity,
};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::TcpSocketId;
use rvisor_kernel_net::wire::nic::{
    NIC_FLAG_GSO, NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NicFrameMeta, TxFrameSink,
};
use rvisor_protocol::{JobId, ProjectId};

use super::admission::{Admission, Holdings, admits};
use super::tcp::{Phase, TcpFlow, stack_config};
use super::timers::SWEEP_INTERVAL;
use super::udp::UdpFlow;
use super::{Counters, HostUplinkConfig, Msg, Shared, WAKER, current_thread_id, descriptor_budget};
use crate::address::{TransportMeta, parse_ip_packet_with_gso, tcp_flags};
use crate::nic::{NicFrame, NicFrameFlags, VirtNicFrameHeader};
use crate::switch::{EgressReturn, ReturnError};

/// Local address of every gateway stack. It never appears on the wire: the stack only answers
/// from the addresses sandboxes dial.
const GATEWAY_IPV4: Ipv4Addr = Ipv4Addr::new(192, 0, 0, 8);

const CHUNK: usize = 64 << 10;
/// How soon a full sandbox NIC is offered its frames again when nothing else wakes the loop,
/// doubling up to the maximum while it stays full.
const NIC_FULL_RETRY: Duration = Duration::from_millis(1);
const NIC_FULL_RETRY_MAX: Duration = Duration::from_millis(64);

/// `(source as the switch sees it, destination the sandbox dialled)`.
pub(super) type FlowKey = (SocketAddrV4, SocketAddrV4);

#[derive(Copy, Clone)]
pub(super) enum FlowId {
    Tcp(FlowKey),
    Udp(SocketAddrV4),
}

pub(super) struct Sandbox {
    pub(super) stack: NetStack,
    pub(super) listener: TcpSocketId,
    pub(super) tcp: HashMap<FlowKey, TcpFlow>,
    pub(super) waits: HashMap<WaitToken, FlowKey>,
    pub(super) udp: HashMap<SocketAddrV4, UdpFlow>,
    /// Set from every frame the switch hands over for this sandbox.
    pub(super) tenant: ProjectId,
    pub(super) touched: bool,
    /// This sandbox's flows waiting for a turn; the sandbox is on the gateway's `ready` while
    /// `scheduled`.
    pub(super) ready: VecDeque<FlowKey>,
    pub(super) scheduled: bool,
}

pub(super) struct Gateway {
    pub(super) config: HostUplinkConfig,
    pub(super) admission: Admission,
    pub(super) shared: Arc<Shared>,
    pub(super) ret: Weak<dyn EgressReturn>,
    pub(super) poll: Poll,
    pub(super) epoch: Instant,
    pub(super) sandboxes: HashMap<JobId, Sandbox>,
    pub(super) tokens: HashMap<Token, (JobId, FlowId)>,
    next_token: usize,
    pub(super) flows: usize,
    /// Sandboxes with flows waiting for a turn, served one flow each in rotation.
    pub(super) ready: VecDeque<JobId>,
    pub(super) touched: Vec<JobId>,
    pub(super) connect_deadlines: BinaryHeap<Reverse<(Instant, u16, u64, FlowKey)>>,
    pub(super) next_sweep: Option<Instant>,
    /// A sandbox's NIC was full at the last flush: when to offer its frames again.
    pub(super) nic_full_retry: Option<Duration>,
    pub(super) scratch: Vec<u8>,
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

    pub(super) fn now_us(&self) -> u64 {
        1_000_000 + self.epoch.elapsed().as_micros() as u64
    }

    pub(super) fn counters(&self) -> &Counters {
        &self.shared.counters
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
                Msg::ResetFlows(job) => {
                    self.rx_batch.retain(|(id, _)| *id != job);
                    self.remove_sandbox(job);
                    self.count(|c| &c.sandbox_flow_resets);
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

    pub(super) fn sandbox(&mut self, job: JobId) -> &mut Sandbox {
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

    pub(super) fn touch(&mut self, job: JobId) {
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
    pub(super) fn after_stack(&mut self, job: JobId, actions: DeferredActions) {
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

    pub(super) fn schedule(&mut self, job: JobId, key: FlowKey) {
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

    pub(super) fn count(&self, counter: impl Fn(&Counters) -> &AtomicU64) {
        counter(self.counters()).fetch_add(1, Ordering::Relaxed);
    }

    /// Deliver a frame built outside a stack. Nothing retransmits it, so a full NIC drops it.
    pub(super) fn deliver(&mut self, job: JobId, frame: NicFrame) {
        if let Some(ret) = self.ret.upgrade()
            && let Err(ReturnError::Gone) = ret.deliver(job, frame)
        {
            self.gone.push(job);
        }
    }

    pub(super) fn next_token(&mut self) -> Token {
        self.next_token += 1;
        Token(self.next_token)
    }

    /// Current flow holdings for `job` and its tenant, for [`admits`].
    pub(super) fn holdings(&self, job: JobId, udp: bool) -> Option<Holdings> {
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
    pub(super) fn has_room(&self, job: JobId, udp: bool) -> bool {
        self.holdings(job, udp)
            .is_some_and(|h| admits(&self.config, h))
    }

    // ------------------------------------------------------------------------
    // Output & teardown
    // ------------------------------------------------------------------------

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
        // Clear any stale scheduling entries so an immediate post-rollback frame for the same
        // `job_id` in the same event-loop pass cannot create duplicate `ready`/`touched` entries.
        self.ready.retain(|id| *id != job);
        self.touched.retain(|id| *id != job);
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
