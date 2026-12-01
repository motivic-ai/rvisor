//! Framed `"RVMB"` TCP RPC server exposing a [`MembershipNode`] to workers,
//! scheduler shards, autoscalers, switches, and edges with slowloris protection,
//! race-free snapshot-to-stream event push, lag disconnect, quiet peer disconnect
//! detection, and clean zero-leak thread teardown.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_svid::{MtlsServerStream, MtlsTcpAcceptor};

use crate::error::{MembershipError, RpcErrorInfo};
use crate::events::{MAX_SUBSCRIBER_QUEUE_LEN, RecvSequencedError, SubChannel};
use crate::mtls::{
    MembershipMtlsConfig, MembershipMtlsError, MembershipPeerRole, VerifiedMembershipPeer,
    verify_membership_peer,
};
use crate::node::MembershipNode;
use crate::types::{MembershipEvent, WorkerStatus};
use crate::wire::{
    MembershipIo, MembershipMessage, read_tcp_frame_with_deadlines, write_membership_frame,
};

/// Default upper bound on concurrent client TCP connections accepted by [`MembershipServer`].
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

/// Default maximum idle time waiting for the first byte of the next client RPC frame.
pub const DEFAULT_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Default total monotonic deadline to finish reading a frame once its first byte arrives.
pub const DEFAULT_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Default periodic wakeup interval for probing quiet `SubscribeEvents` TCP peers.
pub const DEFAULT_SUBSCRIBER_PROBE_INTERVAL: Duration = Duration::from_millis(200);

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);

/// Configuration for [`MembershipServer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipServerConfig {
    pub max_connections: usize,
    pub write_timeout: Option<Duration>,
    /// Maximum idle duration waiting between RPC frames before disconnecting.
    pub idle_read_timeout: Duration,
    /// Total monotonic deadline to receive all remaining bytes of a frame once
    /// byte 0 arrives (defeats 1-byte-per-tick slowloris attacks).
    pub frame_read_timeout: Duration,
    /// Interval between liveness probes on idle `SubscribeEvents` TCP connections.
    pub subscriber_probe_interval: Duration,
    /// Per-subscriber bounded event queue capacity; lagging TCP subscribers are
    /// disconnected immediately so they reconnect and resync cleanly.
    pub subscriber_queue_cap: usize,
}

impl Default for MembershipServerConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            write_timeout: Some(WRITE_TIMEOUT),
            idle_read_timeout: DEFAULT_IDLE_READ_TIMEOUT,
            frame_read_timeout: DEFAULT_FRAME_READ_TIMEOUT,
            subscriber_probe_interval: DEFAULT_SUBSCRIBER_PROBE_INTERVAL,
            subscriber_queue_cap: MAX_SUBSCRIBER_QUEUE_LEN,
        }
    }
}

struct ServerMtlsState {
    acceptor: MtlsTcpAcceptor,
    trust_domain: String,
    region: String,
    allowed_roles: Vec<MembershipPeerRole>,
}

impl ServerMtlsState {
    fn from_config(config: MembershipMtlsConfig) -> Result<Self, MembershipMtlsError> {
        let acceptor = config.build_acceptor()?;
        Ok(Self {
            acceptor,
            trust_domain: config.trust_domain,
            region: config.region,
            allowed_roles: config.allowed_roles,
        })
    }

    fn accept_stream(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsServerStream, VerifiedMembershipPeer), MembershipMtlsError> {
        let stream = self.acceptor.accept(tcp)?;
        let peer = verify_membership_peer(
            stream.peer_svid(),
            &self.trust_domain,
            &self.region,
            &self.allowed_roles,
        )?;
        Ok((stream, peer))
    }
}

struct ServerShared {
    node: Arc<MembershipNode>,
    mtls: Option<ServerMtlsState>,
    stop: AtomicBool,
    max_connections: usize,
    write_timeout: Option<Duration>,
    idle_read_timeout: Duration,
    frame_read_timeout: Duration,
    subscriber_probe_interval: Duration,
    subscriber_queue_cap: usize,
    active_connections: AtomicUsize,
    next_conn_id: AtomicU64,
    active_streams: Mutex<HashMap<u64, TcpStream>>,
    active_subs: Mutex<Vec<Weak<SubChannel>>>,
    client_threads: Mutex<Vec<JoinHandle<()>>>,
}

impl ServerShared {
    fn reap_finished_threads(&self) {
        let mut guard = self
            .client_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut idx = 0;
        while idx < guard.len() {
            if guard[idx].is_finished() {
                let h = guard.swap_remove(idx);
                let _ = h.join();
            } else {
                idx += 1;
            }
        }
    }

    /// Register `weak` for server shutdown wakeup, returning `false` if shutdown
    /// already started.
    fn register_sub(&self, weak: Weak<SubChannel>) -> bool {
        let mut guard = self.active_subs.lock().unwrap_or_else(|e| e.into_inner());
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        guard.retain(|w| w.strong_count() > 0);
        guard.push(weak);
        true
    }
}

struct ConnGuard {
    conn_id: u64,
    shared: Arc<ServerShared>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut streams = self
            .shared
            .active_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(s) = streams.remove(&self.conn_id) {
            let _ = s.shutdown(Shutdown::Both);
        }
        self.shared
            .active_connections
            .fetch_sub(1, Ordering::AcqRel);
    }
}

/// Framed `"RVMB"` TCP RPC server serving a [`MembershipNode`].
pub struct MembershipServer {
    local_addr: SocketAddr,
    shared: Arc<ServerShared>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl MembershipServer {
    /// Bind an ephemeral loopback address (`127.0.0.1:0`) with default settings.
    pub fn bind_ephemeral(node: Arc<MembershipNode>) -> Result<Self, MembershipError> {
        Self::bind("127.0.0.1:0".parse().unwrap(), node)
    }

    /// Bind `bind_addr` with default settings.
    pub fn bind(bind_addr: SocketAddr, node: Arc<MembershipNode>) -> Result<Self, MembershipError> {
        Self::bind_with_config(bind_addr, node, MembershipServerConfig::default())
    }

    /// Bind an ephemeral loopback address (`127.0.0.1:0`) with default settings and mTLS 1.3.
    pub fn bind_ephemeral_with_mtls(
        node: Arc<MembershipNode>,
        mtls_config: MembershipMtlsConfig,
    ) -> Result<Self, MembershipError> {
        Self::bind_with_mtls(
            "127.0.0.1:0".parse().unwrap(),
            node,
            MembershipServerConfig::default(),
            mtls_config,
        )
    }

    /// Bind `bind_addr` with explicit [`MembershipServerConfig`].
    pub fn bind_with_config(
        bind_addr: SocketAddr,
        node: Arc<MembershipNode>,
        config: MembershipServerConfig,
    ) -> Result<Self, MembershipError> {
        Self::bind_inner(bind_addr, node, config, None)
    }

    /// Bind `bind_addr` with explicit [`MembershipServerConfig`] and SPIFFE X.509-SVID mTLS 1.3
    /// transport authentication.
    ///
    /// TLS 1.3 handshakes and peer SPIFFE role/region authorization execute inside each
    /// per-connection handler thread so slow or unauthenticated peers never block the accept
    /// loop.
    pub fn bind_with_mtls(
        bind_addr: SocketAddr,
        node: Arc<MembershipNode>,
        config: MembershipServerConfig,
        mtls_config: MembershipMtlsConfig,
    ) -> Result<Self, MembershipError> {
        let mtls = ServerMtlsState::from_config(mtls_config)?;
        Self::bind_inner(bind_addr, node, config, Some(mtls))
    }

    fn bind_inner(
        bind_addr: SocketAddr,
        node: Arc<MembershipNode>,
        config: MembershipServerConfig,
        mtls: Option<ServerMtlsState>,
    ) -> Result<Self, MembershipError> {
        if config.max_connections == 0 {
            return Err(MembershipError::InvalidConfig(
                "max_connections must be > 0".into(),
            ));
        }
        if config.idle_read_timeout.is_zero() {
            return Err(MembershipError::InvalidConfig(
                "idle_read_timeout must be > 0".into(),
            ));
        }
        if config.frame_read_timeout.is_zero() {
            return Err(MembershipError::InvalidConfig(
                "frame_read_timeout must be > 0".into(),
            ));
        }
        if config.subscriber_probe_interval.is_zero() {
            return Err(MembershipError::InvalidConfig(
                "subscriber_probe_interval must be > 0".into(),
            ));
        }
        if config.subscriber_queue_cap == 0 {
            return Err(MembershipError::InvalidConfig(
                "subscriber_queue_cap must be > 0".into(),
            ));
        }

        let listener = TcpListener::bind(bind_addr)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;

        let shared = Arc::new(ServerShared {
            node,
            mtls,
            stop: AtomicBool::new(false),
            max_connections: config.max_connections,
            write_timeout: config.write_timeout,
            idle_read_timeout: config.idle_read_timeout,
            frame_read_timeout: config.frame_read_timeout,
            subscriber_probe_interval: config.subscriber_probe_interval,
            subscriber_queue_cap: config.subscriber_queue_cap,
            active_connections: AtomicUsize::new(0),
            next_conn_id: AtomicU64::new(1),
            active_streams: Mutex::new(HashMap::new()),
            active_subs: Mutex::new(Vec::new()),
            client_threads: Mutex::new(Vec::new()),
        });

        let accept_shared = Arc::clone(&shared);
        let accept_handle = thread::Builder::new()
            .name("rvmb-accept".into())
            .spawn(move || {
                accept_loop(listener, accept_shared);
            })?;

        Ok(Self {
            local_addr,
            shared,
            accept_thread: Mutex::new(Some(accept_handle)),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn node(&self) -> &Arc<MembershipNode> {
        &self.shared.node
    }

    pub fn active_connections(&self) -> usize {
        self.shared.active_connections.load(Ordering::Acquire)
    }

    /// Gracefully shut down the listener, close active sockets & event subscriptions,
    /// and join all accept and client handler threads without leaks or hangs.
    pub fn shutdown(&self) {
        if self.shared.stop.swap(true, Ordering::AcqRel) {
            return;
        }

        // Close all server-attached subscriber channels so streaming writers exit immediately.
        {
            let mut subs = self
                .shared
                .active_subs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for weak in subs.drain(..) {
                if let Some(ch) = weak.upgrade() {
                    ch.close();
                }
            }
        }

        // Shut down every active TCP socket to wake blocked readers/writers immediately.
        {
            let mut streams = self
                .shared
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, s) in streams.drain() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }

        // Non-blocking listener observes `stop` within `ACCEPT_POLL_SLEEP` without a wake-dial.
        if let Some(h) = self
            .accept_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }

        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self
                .shared
                .client_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for MembershipServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<ServerShared>) {
    while !shared.stop.load(Ordering::Acquire) {
        let stream = match listener.accept() {
            Ok((stream, _peer)) => stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                shared.reap_finished_threads();
                thread::sleep(ACCEPT_POLL_SLEEP);
                continue;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                if shared.stop.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(ACCEPT_POLL_SLEEP);
                continue;
            }
        };

        shared.reap_finished_threads();

        // Ensure accepted sockets are blocking (BSD/macOS can inherit O_NONBLOCK from listener).
        if stream.set_nonblocking(false).is_err() {
            let _ = stream.shutdown(Shutdown::Both);
            continue;
        }

        // Enforce connection cap atomically.
        let prev = shared.active_connections.fetch_add(1, Ordering::AcqRel);
        if prev >= shared.max_connections || shared.stop.load(Ordering::Acquire) {
            shared.active_connections.fetch_sub(1, Ordering::AcqRel);
            let _ = stream.shutdown(Shutdown::Both);
            if shared.stop.load(Ordering::Acquire) {
                break;
            }
            continue;
        }

        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(shared.write_timeout);

        // Reject cleanly if we cannot clone the socket for shutdown tracking.
        let Ok(cloned) = stream.try_clone() else {
            shared.active_connections.fetch_sub(1, Ordering::AcqRel);
            let _ = stream.shutdown(Shutdown::Both);
            continue;
        };

        let conn_id = shared.next_conn_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut streams = shared
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if shared.stop.load(Ordering::Acquire) {
                drop(streams);
                shared.active_connections.fetch_sub(1, Ordering::AcqRel);
                let _ = stream.shutdown(Shutdown::Both);
                break;
            }
            streams.insert(conn_id, cloned);
        }

        let conn_shared = Arc::clone(&shared);
        let spawn_res = thread::Builder::new()
            .name(format!("rvmb-conn-{conn_id}"))
            .spawn(move || {
                let _guard = ConnGuard {
                    conn_id,
                    shared: Arc::clone(&conn_shared),
                };
                handle_client(stream, conn_shared);
            });

        match spawn_res {
            Ok(handle) => {
                let mut threads = shared
                    .client_threads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                threads.push(handle);
            }
            Err(_) => {
                let mut streams = shared
                    .active_streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(s) = streams.remove(&conn_id) {
                    let _ = s.shutdown(Shutdown::Both);
                }
                shared.active_connections.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

fn handle_client(tcp: TcpStream, shared: Arc<ServerShared>) {
    let mut stream = match &shared.mtls {
        Some(mtls) => match mtls.accept_stream(tcp) {
            Ok((tls_stream, _peer)) => MembershipIo::MtlsServer(Box::new(tls_stream)),
            Err(_) => return,
        },
        None => MembershipIo::Plain(tcp),
    };
    let _ = stream.set_write_timeout(shared.write_timeout);

    while !shared.stop.load(Ordering::Acquire) {
        let (hdr, msg) = match read_tcp_frame_with_deadlines(
            &mut stream,
            Some(shared.idle_read_timeout),
            shared.frame_read_timeout,
            Some(&shared.stop),
        ) {
            Ok(pair) => pair,
            Err(_) => break,
        };
        if shared.stop.load(Ordering::Acquire) {
            break;
        }

        match msg {
            MembershipMessage::SubscribeEvents {
                send_initial_workers,
            } => {
                handle_subscribe_stream(
                    &mut stream,
                    hdr.correlation_id,
                    send_initial_workers,
                    &shared,
                );
                break;
            }
            other => {
                let reply = dispatch_rpc(&shared.node, other);
                if write_membership_frame(&mut stream, hdr.correlation_id, &reply).is_err() {
                    break;
                }
            }
        }
    }
}

fn handle_subscribe_stream(
    stream: &mut MembershipIo,
    correlation_id: u64,
    send_initial_workers: bool,
    shared: &ServerShared,
) {
    // 1. Register subscriber BEFORE snapshotting or sending ack so every event after
    //    `snapshot_seq` is guaranteed queued on `sub` with zero missed transitions.
    let sub = shared
        .node
        .subscribe_with_capacity(shared.subscriber_queue_cap);
    if !shared.register_sub(sub.weak_channel()) {
        return;
    }

    // 2. Atomically capture `(initial_workers, snapshot_seq)` on the Raft actor thread
    //    so all queued live events with `ev_seq <= snapshot_seq` can be skipped cleanly.
    let (initial_workers, snapshot_seq) = if send_initial_workers {
        match shared.node.snapshot_workers_with_event_seq(false) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = write_membership_frame(
                    stream,
                    correlation_id,
                    &MembershipMessage::SubscribeEventsAck {
                        ok: false,
                        error: Some(RpcErrorInfo::from_error(&err)),
                    },
                );
                return;
            }
        }
    } else {
        (Vec::new(), 0)
    };

    if write_membership_frame(
        stream,
        correlation_id,
        &MembershipMessage::SubscribeEventsAck {
            ok: true,
            error: None,
        },
    )
    .is_err()
    {
        return;
    }

    let mut seq = 1u64;
    for w in initial_workers {
        let status = w.status;
        let wid = w.worker_id;
        let lt = w.lease_term;
        if write_membership_frame(
            stream,
            seq,
            &MembershipMessage::Event(MembershipEvent::WorkerJoined(w)),
        )
        .is_err()
        {
            return;
        }
        seq += 1;
        match status {
            WorkerStatus::Draining { drain_until_ms } => {
                if write_membership_frame(
                    stream,
                    seq,
                    &MembershipMessage::Event(MembershipEvent::WorkerDraining {
                        worker_id: wid,
                        lease_term: lt,
                        drain_until_ms,
                    }),
                )
                .is_err()
                {
                    return;
                }
                seq += 1;
            }
            WorkerStatus::Cordoned => {
                if write_membership_frame(
                    stream,
                    seq,
                    &MembershipMessage::Event(MembershipEvent::WorkerCordoned {
                        worker_id: wid,
                        lease_term: lt,
                    }),
                )
                .is_err()
                {
                    return;
                }
                seq += 1;
            }
            WorkerStatus::Active | WorkerStatus::Departed { .. } => {}
        }
    }

    while !shared.stop.load(Ordering::Acquire) {
        match sub.recv_sequenced_timeout(shared.subscriber_probe_interval) {
            Ok((ev_seq, ev)) => {
                if shared.stop.load(Ordering::Acquire) || sub.dropped_count() > 0 {
                    break;
                }
                if ev_seq <= snapshot_seq {
                    continue;
                }
                if write_membership_frame(stream, seq, &MembershipMessage::Event(ev)).is_err() {
                    break;
                }
                seq += 1;
            }
            Err(RecvSequencedError::Timeout) => {
                if shared.stop.load(Ordering::Acquire)
                    || sub.dropped_count() > 0
                    || is_peer_disconnected(stream.tcp_ref(), shared.write_timeout)
                {
                    break;
                }
            }
            Err(RecvSequencedError::Lagged(_)) | Err(RecvSequencedError::Closed) => break,
        }
    }
}

/// Non-blocking TCP `peek` probe to detect peer FIN/RST on quiet `SubscribeEvents`
/// streams without waiting for the next membership event.
fn is_peer_disconnected(stream: &TcpStream, write_timeout: Option<Duration>) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let mut byte = [0u8; 1];
    let disconnected = match stream.peek(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => false,
        Err(_) => true,
    };
    if stream.set_nonblocking(false).is_err() {
        return true;
    }
    let _ = stream.set_write_timeout(write_timeout);
    disconnected
}

fn dispatch_rpc(node: &MembershipNode, msg: MembershipMessage) -> MembershipMessage {
    match msg {
        MembershipMessage::Ping => MembershipMessage::Pong {
            node_id: node.node_id(),
            is_leader: node.is_leader(),
            leader_id: node.leader_id(),
            leader_term: node.leader_term(),
            commit_index: node.commit_index(),
        },
        MembershipMessage::Join { request, locality } => {
            let res = if locality.region_id.is_empty()
                && locality.az_id.is_empty()
                && locality.vpc_id.is_empty()
            {
                node.join(request)
            } else {
                node.join_with_locality(request, locality)
            };
            match res {
                Ok(outcome) => MembershipMessage::JoinReply {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(err) => MembershipMessage::JoinReply {
                    outcome: None,
                    error: Some(RpcErrorInfo::from_error(&err)),
                },
            }
        }
        MembershipMessage::RenewLease {
            worker_id,
            lease_term,
            draining,
            drain_until_ms,
        } => match node.renew_lease(worker_id, lease_term, draining, drain_until_ms) {
            Ok(outcome) => MembershipMessage::RenewLeaseReply {
                outcome: Some(outcome),
                error: None,
            },
            Err(err) => MembershipMessage::RenewLeaseReply {
                outcome: None,
                error: Some(RpcErrorInfo::from_error(&err)),
            },
        },
        MembershipMessage::MarkDraining {
            worker_id,
            lease_term,
            drain_until_ms,
        } => match node.mark_draining(worker_id, lease_term, drain_until_ms) {
            Ok(record) => MembershipMessage::MarkDrainingReply {
                record: Some(record),
                error: None,
            },
            Err(err) => MembershipMessage::MarkDrainingReply {
                record: None,
                error: Some(RpcErrorInfo::from_error(&err)),
            },
        },
        MembershipMessage::MarkCordoned {
            worker_id,
            lease_term,
        } => match node.mark_cordoned(worker_id, lease_term) {
            Ok(record) => MembershipMessage::MarkCordonedReply {
                record: Some(record),
                error: None,
            },
            Err(err) => MembershipMessage::MarkCordonedReply {
                record: None,
                error: Some(RpcErrorInfo::from_error(&err)),
            },
        },
        MembershipMessage::UncordonWorker {
            worker_id,
            lease_term,
        } => match node.uncordon_worker(worker_id, lease_term) {
            Ok(record) => MembershipMessage::UncordonWorkerReply {
                record: Some(record),
                error: None,
            },
            Err(err) => MembershipMessage::UncordonWorkerReply {
                record: None,
                error: Some(RpcErrorInfo::from_error(&err)),
            },
        },
        MembershipMessage::MarkCloudTerminated {
            worker_id,
            expected_lease_term,
        } => {
            let res = match expected_lease_term {
                Some(lt) => node.mark_cloud_terminated_fenced(worker_id, lt),
                None => node.mark_cloud_terminated(worker_id),
            };
            match res {
                Ok(record) => MembershipMessage::MarkCloudTerminatedReply {
                    record: Some(record),
                    error: None,
                },
                Err(err) => MembershipMessage::MarkCloudTerminatedReply {
                    record: None,
                    error: Some(RpcErrorInfo::from_error(&err)),
                },
            }
        }
        MembershipMessage::MarkDrainCompleted {
            worker_id,
            lease_term,
        } => match node.mark_drain_completed(worker_id, lease_term) {
            Ok(record) => MembershipMessage::MarkDrainCompletedReply {
                record: Some(record),
                error: None,
            },
            Err(err) => MembershipMessage::MarkDrainCompletedReply {
                record: None,
                error: Some(RpcErrorInfo::from_error(&err)),
            },
        },
        MembershipMessage::ListWorkers { include_departed } => {
            match node.list_workers(include_departed) {
                Ok(workers) => MembershipMessage::ListWorkersReply {
                    workers,
                    error: None,
                },
                Err(err) => MembershipMessage::ListWorkersReply {
                    workers: Vec::new(),
                    error: Some(RpcErrorInfo::from_error(&err)),
                },
            }
        }
        MembershipMessage::GetGroupReplicas { group_id } => match node.get_group_replicas(group_id)
        {
            Ok(replicas) => MembershipMessage::GetGroupReplicasReply {
                replicas,
                error: None,
            },
            Err(err) => MembershipMessage::GetGroupReplicasReply {
                replicas: None,
                error: Some(RpcErrorInfo::from_error(&err)),
            },
        },
        MembershipMessage::SetGroupReplicas { group_id, replicas } => {
            match node.set_group_replicas(group_id, replicas) {
                Ok(raft_index) => MembershipMessage::SetGroupReplicasReply {
                    raft_index,
                    error: None,
                },
                Err(err) => MembershipMessage::SetGroupReplicasReply {
                    raft_index: 0,
                    error: Some(RpcErrorInfo::from_error(&err)),
                },
            }
        }
        MembershipMessage::UpdateRegionStatus {
            region_id,
            state,
            expected_epoch,
            updated_at_unix_ms,
            reason,
        } => match node.update_region_status(
            region_id,
            state,
            expected_epoch,
            updated_at_unix_ms,
            reason,
        ) {
            Ok(record) => MembershipMessage::UpdateRegionStatusReply {
                record: Some(record),
                error: None,
            },
            Err(err) => MembershipMessage::UpdateRegionStatusReply {
                record: None,
                error: Some(RpcErrorInfo::from_error(&err)),
            },
        },
        MembershipMessage::ListRegionStatuses => match node.list_region_statuses() {
            Ok(regions) => MembershipMessage::ListRegionStatusesReply {
                regions,
                error: None,
            },
            Err(err) => MembershipMessage::ListRegionStatusesReply {
                regions: Vec::new(),
                error: Some(RpcErrorInfo::from_error(&err)),
            },
        },
        other => MembershipMessage::SubscribeEventsAck {
            ok: false,
            error: Some(RpcErrorInfo::from_error(&MembershipError::InvalidRequest(
                format!("unexpected request message: {other:?}"),
            ))),
        },
    }
}
