//! Stateless edge control-stream router, migratable warden control endpoint,
//! and resumable client.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::PlacementEpoch;

use crate::router::{LocationLookup, LookupResult};

use super::frame::{
    ControlAuthToken, ControlFrame, ControlStreamError, ResumableByteStream, derive_control_ipv6,
};

/// Default maximum number of concurrent control-stream connections handled by a single
/// [`ControlStreamRouter`].
pub const DEFAULT_MAX_CONNECTIONS: usize = 1024;

/// Maximum time a blocking socket read waits before re-checking the router shutdown flag.
const RELAY_POLL_SLICE: Duration = Duration::from_millis(100);

/// Maximum wall-clock duration allowed for the initial `Open` / `OpenAck` handshake.
const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_secs(5);

struct ConnectionPermit {
    active: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    fn try_acquire(active: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut cur = active.load(Ordering::Acquire);
        loop {
            if cur >= max {
                return None;
            }
            match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Some(Self {
                        active: Arc::clone(active),
                    });
                }
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

// ===========================================================================
// Edge Control Stream Router (Stateless Auth + Location-Based Control Relay)
// ===========================================================================

/// Configuration for [`ControlStreamRouter`].
#[derive(Clone)]
pub struct ControlRouterConfig {
    pub listen_addr: SocketAddr,
    pub control_prefix_48: [u8; 6],
    pub auth_key: Vec<u8>,
    pub connect_timeout: Duration,
}

impl fmt::Debug for ControlRouterConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlRouterConfig")
            .field("listen_addr", &self.listen_addr)
            .field("control_prefix_48", &self.control_prefix_48)
            .field("auth_key", &"<redacted>")
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

/// Metrics tracked by [`ControlStreamRouter`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ControlRouterMetrics {
    pub sessions_opened: u64,
    pub auth_failures: u64,
    pub location_misses: u64,
    pub upstream_errors: u64,
}

/// Edge router authenticating exec/PTY streams and routing them to the target sandbox's
/// dedicated control-endpoint prefix (`control_prefix/48 + job_id`).
///
/// Holds no durable session stream state so edge restarts and sandbox moves are
/// completely transparent to resumable clients.
pub struct ControlStreamRouter {
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    metrics: Arc<Mutex<ControlRouterMetrics>>,
    active_connections: Arc<AtomicUsize>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ControlStreamRouter {
    /// Bind `config.listen_addr` (`127.0.0.1:0` in tests) and spawn the control router
    /// with [`DEFAULT_MAX_CONNECTIONS`] concurrent connection slots.
    pub fn start(
        config: ControlRouterConfig,
        location_lookup: Arc<dyn LocationLookup>,
    ) -> io::Result<Self> {
        Self::start_with_max_connections(config, location_lookup, DEFAULT_MAX_CONNECTIONS)
    }

    /// Bind `config.listen_addr` and spawn the control router with an explicit concurrent
    /// connection cap `max_connections`.
    pub fn start_with_max_connections(
        config: ControlRouterConfig,
        location_lookup: Arc<dyn LocationLookup>,
        max_connections: usize,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen_addr)?;
        let listen_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let metrics = Arc::new(Mutex::new(ControlRouterMetrics::default()));
        let active_connections = Arc::new(AtomicUsize::new(0));

        let stop_bg = Arc::clone(&stop);
        let metrics_bg = Arc::clone(&metrics);
        let active_bg = Arc::clone(&active_connections);

        let accept_thread = thread::Builder::new()
            .name("rvisor-control-router".into())
            .spawn(move || {
                let mut workers: Vec<JoinHandle<()>> = Vec::new();
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            // Clear O_NONBLOCK inherited from the nonblocking listener on BSD/macOS.
                            let _ = stream.set_nonblocking(false);
                            workers.retain(|h| !h.is_finished());

                            let Some(permit) =
                                ConnectionPermit::try_acquire(&active_bg, max_connections)
                            else {
                                let _ = stream.shutdown(Shutdown::Both);
                                drop(stream);
                                continue;
                            };

                            let cfg = config.clone();
                            let loc = Arc::clone(&location_lookup);
                            let met = Arc::clone(&metrics_bg);
                            let stop_worker = Arc::clone(&stop_bg);
                            if let Ok(handle) = thread::Builder::new()
                                .name("rvisor-control-session".into())
                                .spawn(move || {
                                    let _permit = permit;
                                    handle_control_session(stream, cfg, loc, met, stop_worker);
                                })
                            {
                                workers.push(handle);
                            }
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
                for handle in workers {
                    let _ = handle.join();
                }
            })?;

        Ok(Self {
            listen_addr,
            stop,
            metrics,
            active_connections,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn metrics(&self) -> ControlRouterMetrics {
        self.metrics.lock().unwrap().clone()
    }

    pub fn active_connections(&self) -> usize {
        self.active_connections.load(Ordering::Acquire)
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ControlStreamRouter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn handle_control_session(
    mut client: TcpStream,
    config: ControlRouterConfig,
    location_lookup: Arc<dyn LocationLookup>,
    metrics: Arc<Mutex<ControlRouterMetrics>>,
    stop: Arc<AtomicBool>,
) {
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(RELAY_POLL_SLICE));
    let _ = client.set_write_timeout(Some(config.connect_timeout));

    // 1. Read Open frame and authenticate HMAC-SHA256 token.
    let handshake_deadline = Instant::now() + HANDSHAKE_READ_TIMEOUT;
    let open_frame =
        match ControlFrame::read_from_with_stop(&mut client, &stop, Some(handshake_deadline)) {
            Ok(f) => f,
            Err(_) => return,
        };

    let (token, client_ack_offset, client_send_offset) = match open_frame {
        ControlFrame::Open {
            token,
            client_ack_offset,
            client_send_offset,
        } => (token, client_ack_offset, client_send_offset),
        _ => {
            let _ = ControlFrame::Error {
                code: 400,
                message: "expected Open frame".into(),
            }
            .write_to(&mut client);
            return;
        }
    };

    if let Err(err) = token.verify(&config.auth_key, current_unix_ms()) {
        metrics.lock().unwrap().auth_failures += 1;
        let code = match err {
            ControlStreamError::TokenExpired => 401,
            _ => 403,
        };
        let _ = ControlFrame::Error {
            code,
            message: format!("{err}"),
        }
        .write_to(&mut client);
        return;
    }

    // 2. Resolve sandbox's current worker location & derive dedicated control IPv6 address.
    let loc = match location_lookup.lookup_location(token.job_id) {
        LookupResult::Found(l) => l,
        LookupResult::NotFound | LookupResult::Pending => {
            metrics.lock().unwrap().location_misses += 1;
            let _ = ControlFrame::Error {
                code: 404,
                message: "sandbox location unavailable".into(),
            }
            .write_to(&mut client);
            return;
        }
    };
    let control_ipv6 = derive_control_ipv6(config.control_prefix_48, token.job_id);

    if stop.load(Ordering::Acquire) {
        return;
    }

    // 3. Connect to the target worker's warden control endpoint.
    let mut upstream = match TcpStream::connect_timeout(&loc.worker_addr, config.connect_timeout) {
        Ok(s) => s,
        Err(_) => {
            metrics.lock().unwrap().upstream_errors += 1;
            let _ = ControlFrame::Error {
                code: 502,
                message: "failed to reach warden control endpoint".into(),
            }
            .write_to(&mut client);
            return;
        }
    };
    let _ = upstream.set_nodelay(true);
    let _ = upstream.set_read_timeout(Some(RELAY_POLL_SLICE));
    let _ = upstream.set_write_timeout(Some(config.connect_timeout));

    // 4. Forward Open to warden endpoint, read OpenAck, stamp control_ipv6 + epoch, and return to client.
    let forward_open = ControlFrame::Open {
        token,
        client_ack_offset,
        client_send_offset,
    };
    if forward_open.write_to(&mut upstream).is_err() {
        metrics.lock().unwrap().upstream_errors += 1;
        return;
    }

    let upstream_deadline = Instant::now() + HANDSHAKE_READ_TIMEOUT;
    let ack = match ControlFrame::read_from_with_stop(&mut upstream, &stop, Some(upstream_deadline))
    {
        Ok(ControlFrame::OpenAck {
            session_id,
            server_ack_offset,
            server_send_offset,
            ..
        }) => ControlFrame::OpenAck {
            session_id,
            server_ack_offset,
            server_send_offset,
            control_ipv6,
            epoch: loc.epoch,
        },
        Ok(other) => {
            let _ = other.write_to(&mut client);
            return;
        }
        Err(_) => {
            metrics.lock().unwrap().upstream_errors += 1;
            return;
        }
    };

    if ack.write_to(&mut client).is_err() {
        return;
    }
    metrics.lock().unwrap().sessions_opened += 1;

    // 5. Bidirectional frame relay between client and warden control endpoint.
    let Ok(mut client_r) = client.try_clone() else {
        return;
    };
    let Ok(mut upstream_w) = upstream.try_clone() else {
        return;
    };

    let stop_c2u = Arc::clone(&stop);
    let session_stop = Arc::new(AtomicBool::new(false));
    let session_stop_c2u = Arc::clone(&session_stop);

    let c2u = thread::spawn(move || {
        let mut buf = [0u8; 16_384];
        loop {
            if stop_c2u.load(Ordering::Acquire) || session_stop_c2u.load(Ordering::Acquire) {
                let _ = upstream_w.shutdown(Shutdown::Both);
                break;
            }
            match client_r.read(&mut buf) {
                Ok(0) => {
                    let _ = upstream_w.shutdown(Shutdown::Write);
                    break;
                }
                Ok(n) => {
                    if upstream_w.write_all(&buf[..n]).is_err() {
                        let _ = client_r.shutdown(Shutdown::Both);
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => {
                    let _ = upstream_w.shutdown(Shutdown::Both);
                    break;
                }
            }
        }
    });

    let mut buf = [0u8; 16_384];
    loop {
        if stop.load(Ordering::Acquire) {
            session_stop.store(true, Ordering::Release);
            let _ = client.shutdown(Shutdown::Both);
            let _ = upstream.shutdown(Shutdown::Both);
            break;
        }
        match upstream.read(&mut buf) {
            Ok(0) => {
                let _ = client.shutdown(Shutdown::Write);
                break;
            }
            Ok(n) => {
                if client.write_all(&buf[..n]).is_err() {
                    let _ = upstream.shutdown(Shutdown::Both);
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => {
                let _ = client.shutdown(Shutdown::Both);
                break;
            }
        }
    }
    let _ = c2u.join();
}

// ===========================================================================
// Migratable Warden Control Endpoint & Resumable Client (for E2E & SDK use)
// ===========================================================================

/// Migratable session state held by the warden's control endpoint (travels across sandbox moves).
#[derive(Clone, Debug)]
pub struct WardenSessionState {
    pub stream: ResumableByteStream,
    /// All contiguous client-to-sandbox bytes delivered to the guest process so far.
    pub received_stdin: Vec<u8>,
    /// Last PTY resize observed.
    pub last_pty_size: Option<(u16, u16)>,
}

/// Warden-side resumable control endpoint hosting exec/PTY sessions on the dedicated control prefix.
///
/// Sessions can be exported with [`Self::export_session`] and imported onto a destination worker's
/// [`WardenControlEndpoint::import_session`] to simulate transparent sandbox live migration.
pub struct WardenControlEndpoint {
    listen_addr: SocketAddr,
    sessions: Arc<Mutex<HashMap<u128, WardenSessionState>>>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl WardenControlEndpoint {
    /// Start a warden control endpoint bound to `listen_addr` (`127.0.0.1:0` in tests).
    ///
    /// When `echo_mode` is `true`, every newly received client byte slice is enqueued on the
    /// outbound resumable stream.
    pub fn start(
        listen_addr: SocketAddr,
        control_prefix_48: [u8; 6],
        epoch: PlacementEpoch,
        max_replay_bytes: usize,
        echo_mode: bool,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(listen_addr)?;
        let actual_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let sessions: Arc<Mutex<HashMap<u128, WardenSessionState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let sessions_bg = Arc::clone(&sessions);
        let stop_bg = Arc::clone(&stop);

        let accept_thread = thread::Builder::new()
            .name("rvisor-warden-ctrl".into())
            .spawn(move || {
                let mut workers: Vec<JoinHandle<()>> = Vec::new();
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // Clear O_NONBLOCK inherited from the nonblocking listener on BSD/macOS.
                            let _ = stream.set_nonblocking(false);
                            workers.retain(|h| !h.is_finished());

                            let s_map = Arc::clone(&sessions_bg);
                            let stop_worker = Arc::clone(&stop_bg);
                            if let Ok(handle) = thread::Builder::new()
                                .name("rvisor-warden-conn".into())
                                .spawn(move || {
                                    handle_warden_conn(
                                        stream,
                                        s_map,
                                        control_prefix_48,
                                        epoch,
                                        max_replay_bytes,
                                        echo_mode,
                                        stop_worker,
                                    );
                                })
                            {
                                workers.push(handle);
                            }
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
                for handle in workers {
                    let _ = handle.join();
                }
            })?;

        Ok(Self {
            listen_addr: actual_addr,
            sessions,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Push outbound bytes from the guest process (stdout/PTY output) into the resumable session
    /// replay buffer (for example while the client is temporarily disconnected during a move!).
    pub fn enqueue_server_output(&self, session_id: u128, data: &[u8]) -> Option<u64> {
        let mut map = self.sessions.lock().unwrap();
        let st = map.get_mut(&session_id)?;
        Some(st.stream.enqueue_outbound(data))
    }

    /// Snapshot and remove a session to transfer it to a destination worker during a live move.
    pub fn export_session(&self, session_id: u128) -> Option<WardenSessionState> {
        self.sessions.lock().unwrap().remove(&session_id)
    }

    /// Install a migrated session on the target worker.
    pub fn import_session(&self, state: WardenSessionState) {
        self.sessions
            .lock()
            .unwrap()
            .insert(state.stream.session_id, state);
    }

    /// Read a clone of the current session state (for assertions in tests).
    pub fn session_state(&self, session_id: u128) -> Option<WardenSessionState> {
        self.sessions.lock().unwrap().get(&session_id).cloned()
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WardenControlEndpoint {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn handle_warden_conn(
    mut sock: TcpStream,
    sessions: Arc<Mutex<HashMap<u128, WardenSessionState>>>,
    control_prefix_48: [u8; 6],
    epoch: PlacementEpoch,
    max_replay_bytes: usize,
    echo_mode: bool,
    stop: Arc<AtomicBool>,
) {
    let _ = sock.set_nodelay(true);
    let _ = sock.set_read_timeout(Some(RELAY_POLL_SLICE));
    let Ok(ControlFrame::Open {
        token,
        client_ack_offset,
        ..
    }) = ControlFrame::read_from_with_stop(&mut sock, &stop, None)
    else {
        return;
    };

    let sid = token.session_id;
    let control_ipv6 = derive_control_ipv6(control_prefix_48, token.job_id);

    // Prepare OpenAck + exact replay of any bytes >= client_ack_offset.
    let (server_ack_offset, replay_bytes) = {
        let mut map = sessions.lock().unwrap();
        let entry = map.entry(sid).or_insert_with(|| WardenSessionState {
            stream: ResumableByteStream::new(sid, max_replay_bytes),
            received_stdin: Vec::new(),
            last_pty_size: None,
        });
        entry.stream.apply_peer_ack(client_ack_offset);
        match entry.stream.replay_from(client_ack_offset) {
            Ok(bytes) => (entry.stream.recv_next_offset(), bytes),
            Err(err) => {
                let _ = ControlFrame::Error {
                    code: 410,
                    message: format!("{err}"),
                }
                .write_to(&mut sock);
                return;
            }
        }
    };

    let open_ack = ControlFrame::OpenAck {
        session_id: sid,
        server_ack_offset,
        server_send_offset: client_ack_offset,
        control_ipv6,
        epoch,
    };
    if open_ack.write_to(&mut sock).is_err() {
        return;
    }

    // Immediately replay every unacknowledged server byte from `client_ack_offset`!
    if !replay_bytes.is_empty()
        && (ControlFrame::Data {
            seq_offset: client_ack_offset,
            payload: replay_bytes,
        })
        .write_to(&mut sock)
        .is_err()
    {
        return;
    }

    // Serve subsequent client frames.
    while let Ok(frame) = ControlFrame::read_from_with_stop(&mut sock, &stop, None) {
        match frame {
            ControlFrame::Data {
                seq_offset,
                payload,
            } => {
                let reply = {
                    let mut map = sessions.lock().unwrap();
                    let Some(entry) = map.get_mut(&sid) else {
                        break;
                    };
                    match entry.stream.receive_inbound(seq_offset, &payload) {
                        Ok(fresh) => {
                            let new_ack = entry.stream.recv_next_offset();
                            let out_chunk = if !fresh.is_empty() {
                                entry.received_stdin.extend_from_slice(&fresh);
                                if echo_mode {
                                    let out_off = entry.stream.enqueue_outbound(&fresh);
                                    Some((out_off, fresh))
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            Ok((new_ack, out_chunk))
                        }
                        Err(err) => Err(err),
                    }
                };

                match reply {
                    Ok((new_ack, out_chunk)) => {
                        let ack_frame = ControlFrame::Ack {
                            ack_offset: new_ack,
                        };
                        if ack_frame.write_to(&mut sock).is_err() {
                            break;
                        }
                        if let Some((out_off, bytes)) = out_chunk
                            && (ControlFrame::Data {
                                seq_offset: out_off,
                                payload: bytes,
                            })
                            .write_to(&mut sock)
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = ControlFrame::Error {
                            code: 409,
                            message: format!("{err}"),
                        }
                        .write_to(&mut sock);
                        break;
                    }
                }
            }
            ControlFrame::Ack { ack_offset } => {
                let mut map = sessions.lock().unwrap();
                if let Some(entry) = map.get_mut(&sid) {
                    entry.stream.apply_peer_ack(ack_offset);
                }
            }
            ControlFrame::ResizePty { cols, rows } => {
                let mut map = sessions.lock().unwrap();
                if let Some(entry) = map.get_mut(&sid) {
                    entry.last_pty_size = Some((cols, rows));
                }
            }
            ControlFrame::Close { .. } => {
                let _ = ControlFrame::Close { exit_code: 0 }.write_to(&mut sock);
                break;
            }
            _ => {}
        }
    }
}

/// Client handle supporting transparent disconnect + reconnect resumption at exact byte offsets.
pub struct ResumableControlClient {
    token: ControlAuthToken,
    stream_state: ResumableByteStream,
    conn: Option<TcpStream>,
    last_control_ipv6: Option<Ipv6Addr>,
    last_epoch: Option<PlacementEpoch>,
}

impl ResumableControlClient {
    pub fn new(token: ControlAuthToken, max_replay_bytes: usize) -> Self {
        let sid = token.session_id;
        Self {
            token,
            stream_state: ResumableByteStream::new(sid, max_replay_bytes),
            conn: None,
            last_control_ipv6: None,
            last_epoch: None,
        }
    }

    /// Connect or reconnect to an edge [`ControlStreamRouter`], automatically replaying
    /// any client bytes unacknowledged by the server and preparing to receive server replays.
    pub fn connect(
        &mut self,
        edge_addr: SocketAddr,
    ) -> Result<(Ipv6Addr, PlacementEpoch), ControlStreamError> {
        let mut sock = TcpStream::connect(edge_addr)?;
        let _ = sock.set_nodelay(true);
        let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));

        ControlFrame::Open {
            token: self.token.clone(),
            client_ack_offset: self.stream_state.recv_next_offset(),
            client_send_offset: self.stream_state.send_next_offset(),
        }
        .write_to(&mut sock)?;

        let ack = ControlFrame::read_from(&mut sock)?;
        let (server_ack_offset, control_ipv6, epoch) = match ack {
            ControlFrame::OpenAck {
                server_ack_offset,
                control_ipv6,
                epoch,
                ..
            } => (server_ack_offset, control_ipv6, epoch),
            ControlFrame::Error { code, message } => {
                return Err(ControlStreamError::RemoteError { code, message });
            }
            _ => return Err(ControlStreamError::MalformedFrame),
        };

        // Prune acknowledged client bytes and replay exact unacknowledged suffix.
        self.stream_state.apply_peer_ack(server_ack_offset);
        let to_replay = self.stream_state.replay_from(server_ack_offset)?;
        if !to_replay.is_empty() {
            ControlFrame::Data {
                seq_offset: server_ack_offset,
                payload: to_replay,
            }
            .write_to(&mut sock)?;
        }

        self.conn = Some(sock);
        self.last_control_ipv6 = Some(control_ipv6);
        self.last_epoch = Some(epoch);
        Ok((control_ipv6, epoch))
    }

    /// Simulate an abrupt network drop (or edge restart / sandbox move cutover).
    pub fn disconnect(&mut self) {
        if let Some(s) = self.conn.take() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Enqueue bytes to send. If connected, transmits immediately; if disconnected, buffers
    /// in the bounded replay window so they transmit seamlessly on next [`Self::connect`].
    pub fn send_bytes(&mut self, data: &[u8]) -> Result<u64, ControlStreamError> {
        let offset = self.stream_state.enqueue_outbound(data);
        if let Some(ref mut sock) = self.conn {
            ControlFrame::Data {
                seq_offset: offset,
                payload: data.to_vec(),
            }
            .write_to(sock)?;
        }
        Ok(offset)
    }

    /// Read frames until at least `target_bytes` of fresh, deduplicated server output are collected.
    pub fn recv_exact_output(
        &mut self,
        target_bytes: usize,
    ) -> Result<Vec<u8>, ControlStreamError> {
        let mut collected = Vec::with_capacity(target_bytes);
        while collected.len() < target_bytes {
            let frame = {
                let sock = self
                    .conn
                    .as_mut()
                    .ok_or_else(|| ControlStreamError::Io("not connected".into()))?;
                ControlFrame::read_from(sock)?
            };
            match frame {
                ControlFrame::Data {
                    seq_offset,
                    payload,
                } => {
                    let fresh = self.stream_state.receive_inbound(seq_offset, &payload)?;
                    collected.extend_from_slice(&fresh);
                    let ack_off = self.stream_state.recv_next_offset();
                    if let Some(ref mut sock) = self.conn {
                        ControlFrame::Ack {
                            ack_offset: ack_off,
                        }
                        .write_to(sock)?;
                    }
                }
                ControlFrame::Ack { ack_offset } => {
                    self.stream_state.apply_peer_ack(ack_offset);
                }
                ControlFrame::Error { code, message } => {
                    return Err(ControlStreamError::RemoteError { code, message });
                }
                ControlFrame::Close { .. } => break,
                _ => {}
            }
        }
        Ok(collected)
    }

    pub const fn recv_offset(&self) -> u64 {
        self.stream_state.recv_next_offset()
    }

    pub const fn send_offset(&self) -> u64 {
        self.stream_state.send_next_offset()
    }

    pub const fn last_control_ipv6(&self) -> Option<Ipv6Addr> {
        self.last_control_ipv6
    }

    pub const fn last_epoch(&self) -> Option<PlacementEpoch> {
        self.last_epoch
    }
}
