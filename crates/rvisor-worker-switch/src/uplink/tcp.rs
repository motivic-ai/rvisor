//! TCP proxy and relay state machine for [`super::gateway::Gateway`].

use std::cmp::Reverse;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use mio::net::TcpStream;
use mio::{Interest, Token};
use rvisor_kernel_net::abi::{DeferredActions, IPPROTO_TCP, SOL_SOCKET};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::nic::{ChecksumMode, NIC_FLAG_RX_CSUM, NicFrameMeta};
use rvisor_protocol::JobId;

use super::Counters;
use super::gateway::{FlowId, FlowKey, Gateway, Sandbox};
use crate::address::{build_ipv4_tcp_packet, tcp_flags};
use crate::nic::NicFrame;

/// Bytes one flow may move per direction before the next flow gets its turn.
const FLOW_BUDGET: usize = 256 << 10;

const EAGAIN: i32 = 11;
const EINPROGRESS: i32 = 115;
/// The least host socket buffer set: no configured value, 0 included, leaves autotuning on.
pub(super) const MIN_HOST_SOCKET_BUFFER: usize = 4 << 10;
const TCP_NODELAY: i32 = 1;
const TCP_INFO: i32 = 11;
const SO_LINGER: i32 = 13;

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum Phase {
    /// The host socket is connecting; the sandbox's SYN is held.
    Connecting,
    /// The stack has the SYN and is finishing the handshake with the sandbox.
    Accepting,
    Open,
}

pub(super) struct TcpFlow {
    pub(super) host: TcpStream,
    /// The admitted address the host socket was asked to connect to.
    pub(super) target: SocketAddr,
    /// When the flow is reset if it is not open yet.
    pub(super) connect_deadline: Instant,
    pub(super) token: Token,
    pub(super) phase: Phase,
    pub(super) syn: Option<NicFrame>,
    pub(super) syn_seq: u32,
    pub(super) conn: Option<TcpSocketId>,
    pub(super) host_readable: bool,
    pub(super) host_writable: bool,
    pub(super) to_host: Vec<u8>,
    pub(super) to_sandbox: Vec<u8>,
    pub(super) sandbox_eof: bool,
    pub(super) host_eof: bool,
    pub(super) host_write_shut: bool,
    pub(super) sandbox_write_shut: bool,
    pub(super) queued: bool,
}

enum Turn {
    Idle,
    More,
    Close {
        reset_sandbox: bool,
        reset_host: bool,
    },
}

impl Gateway {
    pub(super) fn open_tcp(
        &mut self,
        job: JobId,
        key: FlowKey,
        seq: u32,
        syn: NicFrame,
        now: Instant,
    ) {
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

    /// Take the connections the stacks that saw input finished handshakes for, and pair each
    /// with its flow.
    pub(super) fn accept_all(&mut self) {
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
    pub(super) fn turn(&mut self, job: JobId, key: FlowKey) {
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

    pub(super) fn close_tcp(
        &mut self,
        job: JobId,
        key: FlowKey,
        reset_sandbox: bool,
        reset_host: bool,
    ) {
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
}

/// A non-blocking connect from a socket whose kernel buffers are fixed at `(recv, send)` (at
/// least [`MIN_HOST_SOCKET_BUFFER`]), so a sandbox that stops reading (or a server that does)
/// pins no more kernel memory than that per flow; fixing them also turns off autotuning.
pub(super) fn connect_bounded(
    target: SocketAddr,
    (recv, send): (usize, usize),
) -> std::io::Result<TcpStream> {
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

pub(super) fn stack_config(send_buffer: usize) -> TcpConfig {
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
