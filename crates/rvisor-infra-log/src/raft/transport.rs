//! Persistent `TCP_NODELAY` peer transport for replicated Raft groups.
//!
//! Features:
//! - Ephemeral or fixed bind address (`127.0.0.1:0` in tests).
//! - Stream-safe `RVRF` frame reading (via [`crate::raft::wire::read_raft_frame`]).
//! - Bounded per-peer outbound writer queues (`try_send` so a dead or partitioned
//!   peer NEVER blocks the Raft actor thread).
//! - Immediate socket teardown on shutdown/kill, joining every spawned thread cleanly.
//! - Explicit network partition toggle (`set_partitioned`) for testing real TCP partitions.

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::raft::wire::{NodeId, RaftRpc, read_raft_frame};

const PEER_OUTBOUND_QUEUE_CAP: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(50);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_COALESCED_FRAMES: usize = 16;

/// Handle to a Raft node's TCP transport layer.
pub struct TcpTransport {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    partitioned: Arc<AtomicBool>,
    active_streams: Arc<Mutex<Vec<TcpStream>>>,
    peers: HashMap<NodeId, PeerSender>,
    accept_thread: Option<JoinHandle<()>>,
    reader_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

struct PeerSender {
    addr: SocketAddr,
    tx: Option<mpsc::SyncSender<Arc<Vec<u8>>>>,
    thread: Option<JoinHandle<()>>,
}

impl TcpTransport {
    /// Bind `bind_addr` (pass `"127.0.0.1:0"` for ephemeral test ports) and spawn
    /// the accept loop, delivering decoded [`RaftRpc`] frames via `on_msg`.
    pub fn bind<F>(bind_addr: SocketAddr, on_msg: F) -> io::Result<Self>
    where
        F: Fn(RaftRpc) -> bool + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(bind_addr)?;
        let local_addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let partitioned = Arc::new(AtomicBool::new(false));
        let active_streams: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let reader_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let callback = Arc::new(on_msg);

        let stop_bg = Arc::clone(&stop);
        let part_bg = Arc::clone(&partitioned);
        let streams_bg = Arc::clone(&active_streams);
        let readers_bg = Arc::clone(&reader_threads);

        let accept_thread = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = incoming else {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                };
                if part_bg.load(Ordering::Acquire) {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                let _ = stream.set_nodelay(true);
                if let Ok(cloned) = stream.try_clone() {
                    let mut guard = streams_bg.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push(cloned);
                }
                let cb = Arc::clone(&callback);
                let stop_r = Arc::clone(&stop_bg);
                let part_r = Arc::clone(&part_bg);
                let h = thread::spawn(move || {
                    read_loop(stream, cb, stop_r, part_r);
                });
                let mut guard = readers_bg.lock().unwrap_or_else(|e| e.into_inner());
                guard.push(h);
            }
        });

        Ok(Self {
            local_addr,
            stop,
            partitioned,
            active_streams,
            peers: HashMap::new(),
            accept_thread: Some(accept_thread),
            reader_threads,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Return a shared handle to the partition flag + active socket list so the
    /// owning `RaftNode` can simulate network isolation without blocking the actor.
    pub fn partition_handle(&self) -> PartitionControl {
        PartitionControl {
            partitioned: Arc::clone(&self.partitioned),
            active_streams: Arc::clone(&self.active_streams),
        }
    }

    /// Ensure an outbound writer thread exists for `(peer_id, addr)`.
    pub fn register_peer(&mut self, peer_id: NodeId, addr: SocketAddr) {
        if let Some(existing) = self.peers.get(&peer_id)
            && existing.addr == addr
        {
            return;
        }
        if let Some(mut old) = self.peers.remove(&peer_id) {
            old.tx.take();
            if let Some(h) = old.thread.take() {
                let _ = h.join();
            }
        }
        let (tx, rx) = mpsc::sync_channel::<Arc<Vec<u8>>>(PEER_OUTBOUND_QUEUE_CAP);
        let stop = Arc::clone(&self.stop);
        let partitioned = Arc::clone(&self.partitioned);
        let streams = Arc::clone(&self.active_streams);
        let handle = thread::spawn(move || {
            write_loop(addr, rx, stop, partitioned, streams);
        });
        self.peers.insert(
            peer_id,
            PeerSender {
                addr,
                tx: Some(tx),
                thread: Some(handle),
            },
        );
    }

    /// Enqueue an encoded frame to `peer_id` without ever blocking the caller.
    pub fn send_frame(&self, peer_id: NodeId, frame: Vec<u8>) {
        self.send_shared_frame(peer_id, Arc::new(frame));
    }

    /// Enqueue a shared encoded frame to `peer_id` with zero payload cloning across peers.
    pub fn send_shared_frame(&self, peer_id: NodeId, frame: Arc<Vec<u8>>) {
        if self.partitioned.load(Ordering::Acquire) || self.stop.load(Ordering::Acquire) {
            return;
        }
        if let Some(peer) = self.peers.get(&peer_id)
            && let Some(tx) = peer.tx.as_ref()
        {
            let _ = tx.try_send(frame);
        }
    }

    /// Immediately tear down the listener, close all active sockets, and join all threads.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);

        // Close all outbound channel senders first so writer threads unblock on `recv()`.
        let mut peer_handles = Vec::with_capacity(self.peers.len());
        for (_, mut peer) in self.peers.drain() {
            peer.tx.take();
            if let Some(h) = peer.thread.take() {
                peer_handles.push(h);
            }
        }

        // Tear down every active socket so any blocked `read`/`write` returns immediately.
        {
            let mut guard = self
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for s in guard.drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }

        // Wake the blocking `accept()` call on the listener.
        let wake_addr = wake_connect_addr(self.local_addr);
        let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(50));

        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        for h in peer_handles {
            let _ = h.join();
        }
        let readers: Vec<JoinHandle<()>> = {
            let mut guard = self
                .reader_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in readers {
            let _ = h.join();
        }
    }
}

impl Drop for TcpTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Thread-safe handle allowing tests to partition or heal a node's TCP transport.
#[derive(Clone)]
pub struct PartitionControl {
    partitioned: Arc<AtomicBool>,
    active_streams: Arc<Mutex<Vec<TcpStream>>>,
}

impl PartitionControl {
    pub fn set_partitioned(&self, isolated: bool) {
        self.partitioned.store(isolated, Ordering::Release);
        if isolated {
            let mut guard = self
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for s in guard.drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }

    pub fn is_partitioned(&self) -> bool {
        self.partitioned.load(Ordering::Acquire)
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

fn read_loop<F>(
    mut stream: TcpStream,
    on_msg: Arc<F>,
    stop: Arc<AtomicBool>,
    partitioned: Arc<AtomicBool>,
) where
    F: Fn(RaftRpc) -> bool + Send + Sync + 'static,
{
    while !stop.load(Ordering::Acquire) && !partitioned.load(Ordering::Acquire) {
        match read_raft_frame(&mut stream) {
            Ok(msg) => {
                if partitioned.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
                    break;
                }
                if !on_msg(msg) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn write_loop(
    addr: SocketAddr,
    rx: mpsc::Receiver<Arc<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    partitioned: Arc<AtomicBool>,
    active_streams: Arc<Mutex<Vec<TcpStream>>>,
) {
    let mut stream: Option<TcpStream> = None;
    let mut coalesced = Vec::with_capacity(256 * 1024);

    while !stop.load(Ordering::Acquire) {
        let Ok(first) = rx.recv() else {
            break;
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        if partitioned.load(Ordering::Acquire) {
            if let Some(s) = stream.take() {
                let _ = s.shutdown(Shutdown::Both);
            }
            // Drain queued frames while partitioned so reconnect starts fresh.
            while rx.try_recv().is_ok() {}
            continue;
        }

        let mut extra = Vec::new();
        while extra.len() < MAX_COALESCED_FRAMES {
            match rx.try_recv() {
                Ok(more) => extra.push(more),
                Err(_) => break,
            }
        }

        if stream.is_none() {
            if let Ok(s) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                let _ = s.set_nodelay(true);
                let _ = s.set_write_timeout(Some(WRITE_TIMEOUT));
                if let Ok(cloned) = s.try_clone() {
                    let mut guard = active_streams.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push(cloned);
                }
                stream = Some(s);
            } else {
                // Peer unreachable or still binding; drop this frame without stalling.
                continue;
            }
        }

        if let Some(s) = stream.as_mut() {
            let write_res = if extra.is_empty() {
                s.write_all(&first)
            } else {
                coalesced.clear();
                coalesced.extend_from_slice(&first);
                for f in &extra {
                    coalesced.extend_from_slice(f);
                }
                s.write_all(&coalesced)
            };
            if write_res.is_err() {
                let _ = s.shutdown(Shutdown::Both);
                stream = None;
            }
        }
    }

    if let Some(s) = stream.take() {
        let _ = s.shutdown(Shutdown::Both);
    }
}
