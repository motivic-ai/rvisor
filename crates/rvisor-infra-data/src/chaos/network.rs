//! Deterministic loopback TCP `RVRF` proxy mesh for asymmetric partitions, packet drops, and
//! adjacent frame reordering between Raft peers.
//!
//! `rvisor_infra_log::raft::TcpTransport` uses unidirectional outbound TCP connections (`src`
//! connects to `dst` and writes `RVRF` frames; `dst` only reads frames). [`ChaosNetworkProxy`]
//! binds one ephemeral `127.0.0.1:0` listener per ordered pair `(src, dst)` (`src != dst`),
//! reads exact `RVRF` frame boundaries, consults [`FaultController`], and forwards/drops/reorders
//! frames cleanly while maintaining strict stream alignment.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_log::raft::{
    ClusterConfig, MAX_RAFT_FRAME_PAYLOAD, NodeId, RAFT_FRAME_HEADER_LEN, RAFT_FRAME_MAGIC,
};

use super::faults::{FaultController, PacketAction};

const READ_IDLE_TIMEOUT: Duration = Duration::from_millis(15);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(50);
const WRITE_TIMEOUT: Duration = Duration::from_millis(250);

type ActiveStreamMap = Arc<Mutex<HashMap<u64, TcpStream>>>;

struct StreamGuard {
    id: u64,
    streams: ActiveStreamMap,
}

impl StreamGuard {
    fn register(
        stream: &TcpStream,
        streams: &ActiveStreamMap,
        next_id: &AtomicU64,
    ) -> Option<Self> {
        let cloned = stream.try_clone().ok()?;
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, cloned);
        Some(Self {
            id,
            streams: Arc::clone(streams),
        })
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

/// Loopback TCP `RVRF` proxy mesh for a Raft cluster with RAII shutdown on [`Drop`].
pub struct ChaosNetworkProxy {
    node_ids: Vec<NodeId>,
    targets: Arc<RwLock<HashMap<NodeId, SocketAddr>>>,
    proxy_addrs: HashMap<(NodeId, NodeId), SocketAddr>,
    stop: Arc<AtomicBool>,
    active_streams: ActiveStreamMap,
    accept_threads: Vec<JoinHandle<()>>,
    conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl ChaosNetworkProxy {
    /// Start a proxy mesh covering every ordered pair `(src, dst)` (`src != dst`) in `real_addrs`.
    pub fn start(
        real_addrs: &[(NodeId, SocketAddr)],
        faults: Arc<FaultController>,
    ) -> io::Result<Self> {
        let mut node_ids: Vec<NodeId> = real_addrs.iter().map(|&(id, _)| id).collect();
        node_ids.sort_unstable();
        node_ids.dedup();

        let targets_map: HashMap<NodeId, SocketAddr> = real_addrs.iter().copied().collect();
        let targets = Arc::new(RwLock::new(targets_map));
        let stop = Arc::new(AtomicBool::new(false));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let next_stream_id = Arc::new(AtomicU64::new(1));
        let conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let mut proxy_addrs = HashMap::new();
        let mut accept_threads = Vec::new();

        for &src in &node_ids {
            for &dst in &node_ids {
                if src == dst {
                    continue;
                }
                let listener = TcpListener::bind("127.0.0.1:0")?;
                let local_addr = listener.local_addr()?;
                proxy_addrs.insert((src, dst), local_addr);

                let stop_bg = Arc::clone(&stop);
                let targets_bg = Arc::clone(&targets);
                let faults_bg = Arc::clone(&faults);
                let streams_bg = Arc::clone(&active_streams);
                let next_id_bg = Arc::clone(&next_stream_id);
                let conns_bg = Arc::clone(&conn_threads);

                let handle = thread::spawn(move || {
                    for incoming in listener.incoming() {
                        reap_finished(&conns_bg);
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let Ok(inbound) = incoming else {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            continue;
                        };
                        if stop_bg.load(Ordering::Acquire) {
                            let _ = inbound.shutdown(Shutdown::Both);
                            break;
                        }
                        let _ = inbound.set_nodelay(true);
                        let _ = inbound.set_read_timeout(Some(READ_IDLE_TIMEOUT));
                        let in_guard = StreamGuard::register(&inbound, &streams_bg, &next_id_bg);

                        let stop_c = Arc::clone(&stop_bg);
                        let targets_c = Arc::clone(&targets_bg);
                        let faults_c = Arc::clone(&faults_bg);
                        let streams_c = Arc::clone(&streams_bg);
                        let next_id_c = Arc::clone(&next_id_bg);
                        let conn_handle = thread::spawn(move || {
                            let _in_guard = in_guard;
                            proxy_connection(
                                src, dst, inbound, targets_c, faults_c, stop_c, streams_c,
                                next_id_c,
                            );
                        });
                        conns_bg
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(conn_handle);
                    }
                });
                accept_threads.push(handle);
            }
        }

        Ok(Self {
            node_ids,
            targets,
            proxy_addrs,
            stop,
            active_streams,
            accept_threads,
            conn_threads,
        })
    }

    /// Return the proxy listener address that `src` should dial to reach `dst`.
    pub fn proxy_addr(&self, src: NodeId, dst: NodeId) -> Option<SocketAddr> {
        self.proxy_addrs.get(&(src, dst)).copied()
    }

    /// Update the real backend Raft address for `dst` (e.g., if a restarted replica bound a new
    /// ephemeral port).
    pub fn update_target(&self, dst: NodeId, new_addr: SocketAddr) {
        self.targets
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dst, new_addr);
    }

    /// Build a [`ClusterConfig`] for `self_id` where `self_id` points to its own real Raft
    /// address and every peer `peer != self_id` points to `proxy_addr(self_id, peer)`.
    pub fn cluster_config_for(&self, self_id: NodeId) -> ClusterConfig {
        let targets = self.targets.read().unwrap_or_else(|e| e.into_inner());
        let mut addrs = Vec::with_capacity(self.node_ids.len());
        for &id in &self.node_ids {
            let addr = if id == self_id {
                targets[&id]
            } else {
                self.proxy_addrs[&(self_id, id)]
            };
            addrs.push((id, addr));
        }
        ClusterConfig::voters_only(addrs)
    }

    /// Explicitly stop all proxy listeners and join all background threads.
    pub fn shutdown(&mut self) {
        if self.stop.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut guard = self
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, s) in guard.drain() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        for &addr in self.proxy_addrs.values() {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(25));
        }
        for h in self.accept_threads.drain(..) {
            let _ = h.join();
        }
        let conns: Vec<JoinHandle<()>> = {
            let mut guard = self.conn_threads.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in conns {
            let _ = h.join();
        }
    }
}

impl Drop for ChaosNetworkProxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn reap_finished(handles: &Mutex<Vec<JoinHandle<()>>>) {
    let mut finished = Vec::new();
    {
        let mut guard = handles.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < guard.len() {
            if guard[i].is_finished() {
                finished.push(guard.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }
    for h in finished {
        let _ = h.join();
    }
}

enum FrameRead {
    Frame(Vec<u8>),
    IdleTimeout,
    Closed,
}

/// Read one complete `RVRF` frame (`12-byte header + payload_len bytes`) from `stream`.
///
/// Returns `IdleTimeout` only if the read timed out before any byte of the next frame arrived,
/// allowing callers to flush held reordered frames without breaking stream alignment.
fn read_raw_rvrf_frame(stream: &mut TcpStream, stop: &AtomicBool) -> FrameRead {
    let mut header = [0u8; RAFT_FRAME_HEADER_LEN];
    let mut read_so_far = 0usize;
    while read_so_far < RAFT_FRAME_HEADER_LEN {
        if stop.load(Ordering::Acquire) {
            return FrameRead::Closed;
        }
        match stream.read(&mut header[read_so_far..]) {
            Ok(0) => return FrameRead::Closed,
            Ok(n) => read_so_far += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if read_so_far == 0 {
                    return FrameRead::IdleTimeout;
                }
                continue;
            }
            Err(_) => return FrameRead::Closed,
        }
    }

    if header[0..4] != RAFT_FRAME_MAGIC {
        return FrameRead::Closed;
    }
    let payload_len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    if payload_len > MAX_RAFT_FRAME_PAYLOAD {
        return FrameRead::Closed;
    }

    let total_len = RAFT_FRAME_HEADER_LEN + payload_len as usize;
    let mut frame = vec![0u8; total_len];
    frame[..RAFT_FRAME_HEADER_LEN].copy_from_slice(&header);
    let mut offset = RAFT_FRAME_HEADER_LEN;
    while offset < total_len {
        if stop.load(Ordering::Acquire) {
            return FrameRead::Closed;
        }
        match stream.read(&mut frame[offset..]) {
            Ok(0) => return FrameRead::Closed,
            Ok(n) => offset += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => return FrameRead::Closed,
        }
    }

    FrameRead::Frame(frame)
}

#[allow(clippy::too_many_arguments)]
fn proxy_connection(
    src: NodeId,
    dst: NodeId,
    mut inbound: TcpStream,
    targets: Arc<RwLock<HashMap<NodeId, SocketAddr>>>,
    faults: Arc<FaultController>,
    stop: Arc<AtomicBool>,
    active_streams: ActiveStreamMap,
    next_stream_id: Arc<AtomicU64>,
) {
    let mut outbound: Option<(TcpStream, Option<StreamGuard>)> = None;
    let mut held_reorder: Option<Vec<u8>> = None;

    let send_frame = |frame: &[u8], out: &mut Option<(TcpStream, Option<StreamGuard>)>| {
        for attempt in 0..2 {
            if stop.load(Ordering::Acquire) {
                return;
            }
            if out.is_none() {
                let target_addr = {
                    let guard = targets.read().unwrap_or_else(|e| e.into_inner());
                    guard.get(&dst).copied()
                };
                let Some(addr) = target_addr else {
                    return;
                };
                match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                    Ok(s) => {
                        let _ = s.set_nodelay(true);
                        let _ = s.set_write_timeout(Some(WRITE_TIMEOUT));
                        let g = StreamGuard::register(&s, &active_streams, &next_stream_id);
                        *out = Some((s, g));
                    }
                    Err(_) => return,
                }
            }
            if let Some((s, _)) = out.as_mut() {
                if s.write_all(frame).is_ok() {
                    return;
                }
                if let Some((old, g)) = out.take() {
                    let _ = old.shutdown(Shutdown::Both);
                    drop(g);
                }
                if attempt == 1 {
                    return;
                }
            }
        }
    };

    while !stop.load(Ordering::Acquire) {
        match read_raw_rvrf_frame(&mut inbound, &stop) {
            FrameRead::IdleTimeout => {
                if let Some(held) = held_reorder.take()
                    && !faults.is_partitioned(src, dst)
                {
                    send_frame(&held, &mut outbound);
                }
            }
            FrameRead::Closed => {
                if let Some(held) = held_reorder.take()
                    && !stop.load(Ordering::Acquire)
                    && !faults.is_partitioned(src, dst)
                {
                    send_frame(&held, &mut outbound);
                }
                break;
            }
            FrameRead::Frame(frame) => match faults.decide_packet_action(src, dst) {
                PacketAction::DropPartition => {
                    held_reorder = None;
                }
                PacketAction::DropPacket => {}
                PacketAction::Reorder => {
                    if let Some(prev) = held_reorder.take() {
                        // Emit newer frame first, then previously held frame.
                        send_frame(&frame, &mut outbound);
                        send_frame(&prev, &mut outbound);
                    } else {
                        held_reorder = Some(frame);
                    }
                }
                PacketAction::Deliver => {
                    send_frame(&frame, &mut outbound);
                    if let Some(prev) = held_reorder.take() {
                        send_frame(&prev, &mut outbound);
                    }
                }
            },
        }
    }

    if let Some((old, g)) = outbound.take() {
        let _ = old.shutdown(Shutdown::Both);
        drop(g);
    }
    let _ = inbound.shutdown(Shutdown::Both);
}
