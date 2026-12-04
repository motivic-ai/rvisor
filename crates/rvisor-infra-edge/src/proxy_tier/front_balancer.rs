use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::crypto::sha256;

use super::pool::ip_key_bytes;
use super::server::splice_streams;

const DEFAULT_MAX_CONNECTIONS: usize = 1024;

struct ConnectionPermit {
    active: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    fn try_acquire(active: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < max).then_some(cur + 1)
            })
            .ok()
            .map(|_| Self {
                active: Arc::clone(active),
            })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

// ===========================================================================
// 5. Departing Proxy Node Drain: Sticky Front-End Balancer (Hazard B:F4.1)
// ===========================================================================

/// Lifecycle state of an edge proxy node behind [`StickyFrontBalancer`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ProxyNodeState {
    Active,
    Draining { deadline: Instant },
    Stopped,
}

/// Front-end descriptor for one proxy node.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyNodeInfo {
    pub node_id: String,
    pub addr: SocketAddr,
    pub state: ProxyNodeState,
}

/// 5-tuple TCP flow identity (protocol fixed to TCP) pinned by [`StickyFrontBalancer`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FlowTuple {
    pub client_addr: SocketAddr,
    pub dst_addr: SocketAddr,
}

impl FlowTuple {
    fn key_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(40);
        out.extend_from_slice(&ip_key_bytes(self.client_addr.ip()));
        out.extend_from_slice(&self.client_addr.port().to_be_bytes());
        out.extend_from_slice(&ip_key_bytes(self.dst_addr.ip()));
        out.extend_from_slice(&self.dst_addr.port().to_be_bytes());
        out
    }
}

/// Stateful sticky front-end balancer implementing two-phase proxy node draining
/// (`Active -> Draining(deadline) -> Stopped`) to resolve Hazard B:F4.1.
///
/// Consistent hashing alone cannot drain a proxy node because removing a node from the
/// ring immediately reroutes existing long-lived TCP/WebSocket/SSE/gRPC flows to another
/// proxy node that has no TCP/TLS state for them. `StickyFrontBalancer` combines consistent
/// hashing for **new** flows with a stateful sticky flow table keeping **existing** flows
/// pinned to their departing proxy node until they close or the drain deadline expires.
pub struct StickyFrontBalancer {
    nodes: HashMap<String, ProxyNodeInfo>,
    flow_table: HashMap<FlowTuple, String>,
    vnodes_per_node: u32,
}

impl StickyFrontBalancer {
    pub fn new(nodes: Vec<(String, SocketAddr)>, vnodes_per_node: u32) -> Self {
        let mut map = HashMap::new();
        for (node_id, addr) in nodes {
            map.insert(
                node_id.clone(),
                ProxyNodeInfo {
                    node_id,
                    addr,
                    state: ProxyNodeState::Active,
                },
            );
        }
        Self {
            nodes: map,
            flow_table: HashMap::new(),
            vnodes_per_node: vnodes_per_node.max(1),
        }
    }

    pub fn node_state(&self, node_id: &str) -> Option<ProxyNodeState> {
        self.nodes.get(node_id).map(|n| n.state)
    }

    pub fn pinned_flow_count(&self, node_id: &str) -> usize {
        self.flow_table
            .values()
            .filter(|id| id.as_str() == node_id)
            .count()
    }

    /// Transition `node_id` from `Active` to `Draining { deadline }`.
    /// Immediately withdraws it from new placements while keeping existing sticky flows pinned.
    pub fn begin_node_drain(&mut self, node_id: &str, deadline: Instant) -> bool {
        let pinned = self.pinned_flow_count(node_id);
        let Some(node) = self.nodes.get_mut(node_id) else {
            return false;
        };
        if node.state == ProxyNodeState::Active {
            node.state = if pinned == 0 {
                ProxyNodeState::Stopped
            } else {
                ProxyNodeState::Draining { deadline }
            };
            true
        } else {
            false
        }
    }

    /// Route `flow` using the sticky flow table + consistent hashing over `Active` nodes.
    pub fn route_flow(&mut self, flow: FlowTuple, now: Instant) -> Option<ProxyNodeInfo> {
        if let Some(pinned_id) = self.flow_table.get(&flow).cloned()
            && let Some(node) = self.nodes.get(&pinned_id)
        {
            match node.state {
                ProxyNodeState::Active => return Some(node.clone()),
                ProxyNodeState::Draining { deadline } if now < deadline => {
                    return Some(node.clone());
                }
                _ => {
                    self.flow_table.remove(&flow);
                }
            }
        }

        let chosen = self.stateless_consistent_hash_route(flow)?;
        self.flow_table.insert(flow, chosen.node_id.clone());
        Some(chosen)
    }

    /// Naive stateless consistent-hash routing across currently `Active` nodes ONLY
    /// (demonstrates Hazard B:F4.1: withdrawing a node reroutes existing flows immediately).
    pub fn stateless_consistent_hash_route(&self, flow: FlowTuple) -> Option<ProxyNodeInfo> {
        let mut active_nodes: Vec<&ProxyNodeInfo> = self
            .nodes
            .values()
            .filter(|n| n.state == ProxyNodeState::Active)
            .collect();
        if active_nodes.is_empty() {
            return None;
        }
        active_nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));

        let mut ring: Vec<(u64, usize)> =
            Vec::with_capacity(active_nodes.len() * (self.vnodes_per_node as usize));
        for (idx, n) in active_nodes.iter().enumerate() {
            for v in 0..self.vnodes_per_node {
                let mut key = Vec::with_capacity(n.node_id.len() + 8);
                key.extend_from_slice(n.node_id.as_bytes());
                key.push(b'#');
                key.extend_from_slice(&v.to_le_bytes());
                let digest = sha256(&key);
                let pt = u64::from_le_bytes(digest[0..8].try_into().unwrap());
                ring.push((pt, idx));
            }
        }
        ring.sort_unstable_by_key(|&(pt, _)| pt);

        let fdigest = sha256(&flow.key_bytes());
        let target = u64::from_le_bytes(fdigest[0..8].try_into().unwrap());
        let pos = match ring.binary_search_by_key(&target, |&(pt, _)| pt) {
            Ok(i) | Err(i) => i % ring.len(),
        };
        Some(active_nodes[ring[pos].1].clone())
    }

    /// Mark an active flow closed; if its draining node now has 0 pinned flows, transition to `Stopped`.
    pub fn close_flow(&mut self, flow: &FlowTuple) {
        if let Some(node_id) = self.flow_table.remove(flow)
            && self.pinned_flow_count(&node_id) == 0
            && let Some(node) = self.nodes.get_mut(&node_id)
            && matches!(node.state, ProxyNodeState::Draining { .. })
        {
            node.state = ProxyNodeState::Stopped;
        }
    }

    /// Expire any flows pinned to draining nodes whose deadline has passed, transitioning those
    /// nodes to `Stopped`. Returns the number of expired flows.
    pub fn reap_expired_drains(&mut self, now: Instant) -> usize {
        let expired_nodes: HashSet<String> = self
            .nodes
            .values()
            .filter_map(|n| match n.state {
                ProxyNodeState::Draining { deadline } if now >= deadline => Some(n.node_id.clone()),
                _ => None,
            })
            .collect();
        if expired_nodes.is_empty() {
            return 0;
        }
        let before = self.flow_table.len();
        self.flow_table
            .retain(|_, node_id| !expired_nodes.contains(node_id));
        let removed = before - self.flow_table.len();
        for id in expired_nodes {
            if let Some(n) = self.nodes.get_mut(&id) {
                n.state = ProxyNodeState::Stopped;
            }
        }
        removed
    }
}

/// Live TCP front-end balancer backed by [`StickyFrontBalancer`] for end-to-end draining tests.
pub struct StickyTcpFrontBalancer {
    listen_addr: SocketAddr,
    balancer: Arc<Mutex<StickyFrontBalancer>>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl StickyTcpFrontBalancer {
    pub fn start(listen_addr: SocketAddr, nodes: Vec<(String, SocketAddr)>) -> io::Result<Self> {
        let listener = TcpListener::bind(listen_addr)?;
        let actual_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let balancer = Arc::new(Mutex::new(StickyFrontBalancer::new(nodes, 64)));
        let stop = Arc::new(AtomicBool::new(false));
        let active_connections = Arc::new(AtomicUsize::new(0));
        let bal_bg = Arc::clone(&balancer);
        let stop_bg = Arc::clone(&stop);
        let active_bg = Arc::clone(&active_connections);

        let accept_thread = thread::Builder::new()
            .name("rvisor-sticky-front".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((client, client_addr)) => {
                            let Some(permit) =
                                ConnectionPermit::try_acquire(&active_bg, DEFAULT_MAX_CONNECTIONS)
                            else {
                                drop(client);
                                continue;
                            };
                            let _ = client.set_nonblocking(false);
                            let flow = FlowTuple {
                                client_addr,
                                dst_addr: actual_addr,
                            };
                            let target = {
                                let mut b = bal_bg.lock().unwrap();
                                b.route_flow(flow, Instant::now())
                            };
                            let Some(node) = target else {
                                let _ = client.shutdown(Shutdown::Both);
                                continue;
                            };
                            let bal_c = Arc::clone(&bal_bg);
                            let _ = thread::Builder::new()
                                .name("rvisor-sticky-flow".into())
                                .spawn(move || {
                                    let _permit = permit;
                                    if let Ok(backend) = TcpStream::connect_timeout(
                                        &node.addr,
                                        Duration::from_secs(2),
                                    ) {
                                        let _ = client.set_nodelay(true);
                                        let _ = backend.set_nodelay(true);
                                        splice_streams(client, backend);
                                    } else {
                                        let _ = client.shutdown(Shutdown::Both);
                                    }
                                    bal_c.lock().unwrap().close_flow(&flow);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
            })?;

        Ok(Self {
            listen_addr: actual_addr,
            balancer,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn begin_node_drain(&self, node_id: &str, deadline: Instant) -> bool {
        self.balancer
            .lock()
            .unwrap()
            .begin_node_drain(node_id, deadline)
    }

    pub fn node_state(&self, node_id: &str) -> Option<ProxyNodeState> {
        self.balancer.lock().unwrap().node_state(node_id)
    }

    pub fn pinned_flow_count(&self, node_id: &str) -> usize {
        self.balancer.lock().unwrap().pinned_flow_count(node_id)
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for StickyTcpFrontBalancer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
