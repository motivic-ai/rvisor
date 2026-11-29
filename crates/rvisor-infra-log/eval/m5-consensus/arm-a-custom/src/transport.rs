#![forbid(unsafe_code)]

//! Real loopback TCP transport (`127.0.0.1:0`) with persistent `TCP_NODELAY`
//! connections, dedicated non-blocking per-peer writer threads, and immediate
//! socket teardown on node kill.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::wire::{NodeId, RaftMessage};

/// Handle to a node's TCP transport layer.
pub struct TcpTransport {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    active_streams: Arc<Mutex<Vec<TcpStream>>>,
    peers: HashMap<NodeId, PeerSender>,
    accept_thread: Option<JoinHandle<()>>,
    reader_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

struct PeerSender {
    addr: SocketAddr,
    tx: mpsc::SyncSender<Arc<Vec<u8>>>,
    _thread: JoinHandle<()>,
}

impl TcpTransport {
    /// Bind an ephemeral loopback TCP listener (`127.0.0.1:0`) and spawn its accept loop,
    /// delivering decoded `RaftMessage`s via `on_msg`.
    pub fn bind<F>(on_msg: F) -> io::Result<Self>
    where
        F: Fn(RaftMessage) -> bool + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let local_addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let active_streams: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let reader_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let callback = Arc::new(on_msg);

        let stop_bg = Arc::clone(&stop);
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
                let _ = stream.set_nodelay(true);
                if let Ok(cloned) = stream.try_clone() {
                    streams_bg.lock().unwrap().push(cloned);
                }
                let cb = Arc::clone(&callback);
                let stop_r = Arc::clone(&stop_bg);
                let h = thread::spawn(move || {
                    read_loop(stream, cb, stop_r);
                });
                readers_bg.lock().unwrap().push(h);
            }
        });

        Ok(Self {
            local_addr,
            stop,
            active_streams,
            peers: HashMap::new(),
            accept_thread: Some(accept_thread),
            reader_threads,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Ensure an outbound writer thread exists for `(peer_id, addr)`.
    pub fn register_peer(&mut self, peer_id: NodeId, addr: SocketAddr) {
        if let Some(existing) = self.peers.get(&peer_id)
            && existing.addr == addr
        {
            return;
        }
        let (tx, rx) = mpsc::sync_channel::<Arc<Vec<u8>>>(256);
        let stop = Arc::clone(&self.stop);
        let streams = Arc::clone(&self.active_streams);
        let handle = thread::spawn(move || {
            write_loop(addr, rx, stop, streams);
        });
        self.peers.insert(
            peer_id,
            PeerSender {
                addr,
                tx,
                _thread: handle,
            },
        );
    }

    /// Enqueue an encoded frame to `peer_id` without blocking the Raft actor thread.
    pub fn send_frame(&self, peer_id: NodeId, frame: Vec<u8>) {
        self.send_shared_frame(peer_id, Arc::new(frame));
    }

    /// Enqueue a shared encoded frame to `peer_id` with zero payload cloning across peers.
    pub fn send_shared_frame(&self, peer_id: NodeId, frame: Arc<Vec<u8>>) {
        if let Some(peer) = self.peers.get(&peer_id) {
            let _ = peer.tx.try_send(frame);
        }
    }

    /// Immediately terminate the listener and shut down all active sockets (simulates process kill).
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Drop outbound peer channels first so writer threads exit.
        self.peers.clear();
        // Shut down all open TCP sockets so blocked reads/writes unblock immediately.
        {
            let mut guard = self.active_streams.lock().unwrap();
            for s in guard.drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        // Wake the blocking `accept()` call on the listener.
        let _ = TcpStream::connect_timeout(&self.local_addr, Duration::from_millis(50));
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let readers: Vec<JoinHandle<()>> = {
            let mut guard = self.reader_threads.lock().unwrap();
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

fn read_loop<F>(mut stream: TcpStream, on_msg: Arc<F>, stop: Arc<AtomicBool>)
where
    F: Fn(RaftMessage) -> bool + Send + Sync + 'static,
{
    let mut len_buf = [0u8; 4];
    let mut body = Vec::with_capacity(64 * 1024);
    while !stop.load(Ordering::Acquire) {
        if stream.read_exact(&mut len_buf).is_err() {
            break;
        }
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 || len > 64 * 1024 * 1024 {
            break;
        }
        body.resize(len, 0);
        if stream.read_exact(&mut body).is_err() {
            break;
        }
        if let Ok(msg) = RaftMessage::decode_body(&body)
            && !on_msg(msg)
        {
            break;
        }
    }
}

fn write_loop(
    addr: SocketAddr,
    rx: mpsc::Receiver<Arc<Vec<u8>>>,
    stop: Arc<AtomicBool>,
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
        // Fast path: when only one frame is queued, write directly from the shared buffer
        // without copying into `coalesced`; coalesce only if multiple frames are waiting.
        let mut extra = Vec::new();
        while let Ok(more) = rx.try_recv() {
            extra.push(more);
            if extra.len() >= 16 {
                break;
            }
        }

        if stream.is_none() {
            if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_millis(50)) {
                let _ = s.set_nodelay(true);
                let _ = s.set_write_timeout(Some(Duration::from_millis(200)));
                if let Ok(cloned) = s.try_clone() {
                    active_streams.lock().unwrap().push(cloned);
                }
                stream = Some(s);
            } else {
                // Peer temporarily unreachable (e.g. killed or still binding); drop frame.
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
}
