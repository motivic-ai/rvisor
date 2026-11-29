#![forbid(unsafe_code)]

//! Real loopback TCP transport (`127.0.0.1:0`) for TiKV `raft-rs` carrying
//! protobuf-encoded `raft::eraftpb::Message` frames.
//!
//! Uses the exact same persistent `TCP_NODELAY` + per-peer coalescing writer
//! thread + instant `kill()` socket shutdown design as Arm A so transport overhead
//! is 100% apples-to-apples.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use protobuf::Message as ProtoMessage;
use raft::eraftpb::Message as RaftMsg;

pub struct TcpTransport {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    active_streams: Arc<Mutex<Vec<TcpStream>>>,
    peers: HashMap<u64, PeerSender>,
    accept_thread: Option<JoinHandle<()>>,
    reader_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

struct PeerSender {
    addr: SocketAddr,
    tx: mpsc::SyncSender<Vec<u8>>,
    _thread: JoinHandle<()>,
}

impl TcpTransport {
    pub fn bind<F>(on_msg: F) -> io::Result<Self>
    where
        F: Fn(RaftMsg) -> bool + Send + Sync + 'static,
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

    pub fn register_peer(&mut self, peer_id: u64, addr: SocketAddr) {
        if let Some(existing) = self.peers.get(&peer_id)
            && existing.addr == addr
        {
            return;
        }
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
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

    pub fn send_msg(&self, msg: &RaftMsg) {
        let Some(peer) = self.peers.get(&msg.to) else {
            return;
        };
        let Ok(body) = msg.write_to_bytes() else {
            return;
        };
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(&body);
        let _ = peer.tx.try_send(frame);
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.peers.clear();
        {
            let mut guard = self.active_streams.lock().unwrap();
            for s in guard.drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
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
    F: Fn(RaftMsg) -> bool + Send + Sync + 'static,
{
    let mut len_buf = [0u8; 4];
    let mut body = Vec::with_capacity(64 * 1024);
    while !stop.load(Ordering::Acquire) {
        if stream.read_exact(&mut len_buf).is_err() {
            break;
        }
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 || len > 128 * 1024 * 1024 {
            break;
        }
        body.resize(len, 0);
        if stream.read_exact(&mut body).is_err() {
            break;
        }
        if let Ok(msg) = RaftMsg::parse_from_bytes(&body)
            && !on_msg(msg)
        {
            break;
        }
    }
}

fn write_loop(
    addr: SocketAddr,
    rx: mpsc::Receiver<Vec<u8>>,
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
        coalesced.clear();
        coalesced.extend_from_slice(&first);
        while let Ok(more) = rx.try_recv() {
            coalesced.extend_from_slice(&more);
            if coalesced.len() >= 2 * 1024 * 1024 {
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
                continue;
            }
        }

        if let Some(s) = stream.as_mut()
            && s.write_all(&coalesced).is_err()
        {
            let _ = s.shutdown(Shutdown::Both);
            stream = None;
        }
    }
}
