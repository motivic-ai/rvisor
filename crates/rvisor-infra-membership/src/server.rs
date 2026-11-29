//! Framed `"RVMB"` TCP RPC server exposing a [`MembershipNode`] to workers,
//! scheduler shards, autoscalers, switches, and edges with instant event push
//! and clean zero-leak thread teardown.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::error::{MembershipError, RpcErrorInfo};
use crate::events::SubChannel;
use crate::node::MembershipNode;
use crate::types::{MembershipEvent, WorkerStatus};
use crate::wire::{MembershipMessage, read_membership_frame, write_membership_frame};

/// Default upper bound on concurrent client TCP connections accepted by [`MembershipServer`].
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration for [`MembershipServer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipServerConfig {
    pub max_connections: usize,
    pub write_timeout: Option<Duration>,
}

impl Default for MembershipServerConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            write_timeout: Some(WRITE_TIMEOUT),
        }
    }
}

struct ServerShared {
    node: Arc<MembershipNode>,
    stop: AtomicBool,
    max_connections: usize,
    write_timeout: Option<Duration>,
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

    fn register_sub(&self, weak: Weak<SubChannel>) {
        let mut guard = self.active_subs.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|w| w.strong_count() > 0);
        guard.push(weak);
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

    /// Bind `bind_addr` with explicit [`MembershipServerConfig`].
    pub fn bind_with_config(
        bind_addr: SocketAddr,
        node: Arc<MembershipNode>,
        config: MembershipServerConfig,
    ) -> Result<Self, MembershipError> {
        if config.max_connections == 0 {
            return Err(MembershipError::InvalidConfig(
                "max_connections must be > 0".into(),
            ));
        }
        let listener = TcpListener::bind(bind_addr)?;
        let local_addr = listener.local_addr()?;

        let shared = Arc::new(ServerShared {
            node,
            stop: AtomicBool::new(false),
            max_connections: config.max_connections,
            write_timeout: config.write_timeout,
            active_connections: AtomicUsize::new(0),
            next_conn_id: AtomicU64::new(1),
            active_streams: Mutex::new(HashMap::new()),
            active_subs: Mutex::new(Vec::new()),
            client_threads: Mutex::new(Vec::new()),
        });

        let accept_shared = Arc::clone(&shared);
        let accept_handle = thread::spawn(move || {
            accept_loop(listener, accept_shared);
        });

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
    /// and join all accept and client handler threads without leaks.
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

        // Wake the blocking `accept()` call on the listener.
        let wake_addr = wake_connect_addr(self.local_addr);
        let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(50));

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
    for incoming in listener.incoming() {
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        let Ok(stream) = incoming else {
            if shared.stop.load(Ordering::Acquire) {
                break;
            }
            continue;
        };

        shared.reap_finished_threads();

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

        let conn_id = shared.next_conn_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(cloned) = stream.try_clone() {
            let mut streams = shared
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            streams.insert(conn_id, cloned);
        }

        let conn_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            let _guard = ConnGuard {
                conn_id,
                shared: Arc::clone(&conn_shared),
            };
            handle_client(stream, conn_shared);
        });

        let mut threads = shared
            .client_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        threads.push(handle);
    }
}

fn handle_client(mut stream: TcpStream, shared: Arc<ServerShared>) {
    while !shared.stop.load(Ordering::Acquire) {
        let (hdr, msg) = match read_membership_frame(&mut stream) {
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
    stream: &mut TcpStream,
    correlation_id: u64,
    send_initial_workers: bool,
    shared: &ServerShared,
) {
    // 1. Register subscriber BEFORE sending ack so every commit after ack is guaranteed delivered!
    let sub = shared.node.subscribe();
    shared.register_sub(sub.weak_channel());

    let initial_workers = if send_initial_workers {
        match shared.node.list_workers_local(false) {
            Ok(workers) => workers,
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
        Vec::new()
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
    let mut initial_join_terms = HashMap::with_capacity(initial_workers.len());
    for w in initial_workers {
        let status = w.status;
        let wid = w.worker_id;
        let lt = w.lease_term;
        initial_join_terms.insert(wid, lt);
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
        if let WorkerStatus::Draining { drain_until_ms } = status {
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
    }

    while !shared.stop.load(Ordering::Acquire) {
        let Some(ev) = sub.recv() else {
            break;
        };
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        // Avoid duplicating an identical WorkerJoined already emitted in the initial snapshot.
        if let MembershipEvent::WorkerJoined(ref rec) = ev
            && initial_join_terms.get(&rec.worker_id) == Some(&rec.lease_term)
        {
            initial_join_terms.remove(&rec.worker_id);
            continue;
        }
        if write_membership_frame(stream, seq, &MembershipMessage::Event(ev)).is_err() {
            break;
        }
        seq += 1;
    }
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
        MembershipMessage::MarkCloudTerminated { worker_id } => {
            match node.mark_cloud_terminated(worker_id) {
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
        other => MembershipMessage::SubscribeEventsAck {
            ok: false,
            error: Some(RpcErrorInfo::from_error(&MembershipError::InvalidRequest(
                format!("unexpected request message: {other:?}"),
            ))),
        },
    }
}

fn wake_connect_addr(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
        }
        _ => addr,
    }
}
