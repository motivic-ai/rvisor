use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_svid::{
    AttachTicketClaims, AttachTicketPublicKey, AttachTicketVerifier, AttachTicketVerifyOptions,
    TicketError,
};

use crate::control_stream::{ControlAuthToken, ControlFrame, derive_control_ipv6};
use crate::router::{LocationLookup, LookupResult};

use super::config::{
    AttachHandshakeMode, AttachProxyConfig, AttachProxyStats, AttachProxyStatsSnapshot,
    DEFAULT_MAX_CONNECTIONS, RELAY_POLL_SLICE, RESP_SERVER_ACK_OFFSET_HEADER,
    RESP_SERVER_SEND_OFFSET_HEADER, RESP_SESSION_ID_HEADER, SessionEpochTracker,
};
use super::handshake::{
    HandshakeReadError, current_unix_ms, map_ticket_kind, read_handshake, write_error_response,
};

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

/// Dedicated direct interactive attach proxy verifying `rvisor-infra-svid` signed tickets
/// and relaying resumable PTY/exec byte streams directly to the sandbox's isolated control
/// endpoint (`fd00:7276:0001::/48 + JobId`).
pub struct AttachProxy {
    listen_addr: SocketAddr,
    verifier: Arc<AttachTicketVerifier>,
    stats: Arc<AttachProxyStats>,
    stop: Arc<AtomicBool>,
    session_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl AttachProxy {
    /// Bind `config.listen_addr` (`127.0.0.1:0` in tests) and spawn the direct-attach proxy.
    pub fn start(
        config: AttachProxyConfig,
        verifier: Arc<AttachTicketVerifier>,
        location_lookup: Arc<dyn LocationLookup>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen_addr)?;
        let listen_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stats = Arc::new(AttachProxyStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let active_connections = Arc::new(AtomicUsize::new(0));
        let tracker = Arc::new(Mutex::new(SessionEpochTracker::new(
            config.max_tracked_sessions,
        )));
        let session_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let verifier_bg = Arc::clone(&verifier);
        let stats_bg = Arc::clone(&stats);
        let stop_bg = Arc::clone(&stop);
        let threads_bg = Arc::clone(&session_threads);
        let active_bg = Arc::clone(&active_connections);

        let accept_thread = thread::Builder::new()
            .name("rvisor-attach-proxy".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let Some(permit) =
                                ConnectionPermit::try_acquire(&active_bg, DEFAULT_MAX_CONNECTIONS)
                            else {
                                drop(stream);
                                continue;
                            };
                            let _ = stream.set_nonblocking(false);
                            let cfg = config.clone();
                            let ver = Arc::clone(&verifier_bg);
                            let loc = Arc::clone(&location_lookup);
                            let st = Arc::clone(&stats_bg);
                            let tr = Arc::clone(&tracker);
                            let stop_flag = Arc::clone(&stop_bg);
                            if let Ok(handle) = thread::Builder::new()
                                .name("rvisor-attach-session".into())
                                .spawn(move || {
                                    let _permit = permit;
                                    handle_attach_session(stream, cfg, ver, loc, st, tr, stop_flag);
                                })
                            {
                                let mut list = threads_bg.lock().unwrap();
                                // Reap completed session threads so the vector stays bounded.
                                list.retain(|h| !h.is_finished());
                                list.push(handle);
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
            })?;

        Ok(Self {
            listen_addr,
            verifier,
            stats,
            stop,
            session_threads,
            accept_thread: Some(accept_thread),
        })
    }

    /// Returns the bound local TCP address.
    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Returns a shared reference to the underlying [`AttachTicketVerifier`].
    pub fn verifier(&self) -> &Arc<AttachTicketVerifier> {
        &self.verifier
    }

    /// Live-rotates in a new verifying public key (`kid`) without restarting the proxy.
    pub fn add_ticket_key(&self, key: AttachTicketPublicKey) {
        self.verifier.add_key(key);
    }

    /// Retires a verifying public key (`kid`) after its grace window expires.
    pub fn remove_ticket_key(&self, kid: u32) -> bool {
        self.verifier.remove_key(kid)
    }

    /// Atomically replaces the active/grace verifying key set.
    pub fn replace_ticket_keys(&self, keys: impl IntoIterator<Item = AttachTicketPublicKey>) {
        self.verifier.replace_keys(keys);
    }

    /// Returns a point-in-time snapshot of the proxy's lock-free atomic statistics.
    pub fn stats(&self) -> AttachProxyStatsSnapshot {
        self.stats.snapshot()
    }

    /// Gracefully stops the accept loop and joins all active session threads.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut list = self.session_threads.lock().unwrap();
            std::mem::take(&mut *list)
        };
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for AttachProxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn handle_attach_session(
    mut client: TcpStream,
    config: AttachProxyConfig,
    verifier: Arc<AttachTicketVerifier>,
    location_lookup: Arc<dyn LocationLookup>,
    stats: Arc<AttachProxyStats>,
    tracker: Arc<Mutex<SessionEpochTracker>>,
    stop: Arc<AtomicBool>,
) {
    let handshake_deadline = Instant::now() + config.handshake_timeout;
    let _ = client.set_nodelay(true);
    let _ = client.set_write_timeout(Some(config.handshake_timeout));

    // 1. Parse bounded direct-attach handshake (HTTP Upgrade or Raw RVAT) under a single total deadline.
    let hs = match read_handshake(
        &mut client,
        config.max_handshake_header_bytes,
        handshake_deadline,
        &stop,
    ) {
        Ok(hs) => hs,
        Err(HandshakeReadError::TooLarge(mode, msg)) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(&mut client, mode, 413, msg);
            return;
        }
        Err(HandshakeReadError::Malformed(mode, msg)) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(&mut client, mode, 400, &msg);
            return;
        }
        Err(HandshakeReadError::Io) => return,
    };
    if stop.load(Ordering::Acquire) {
        return;
    }

    // 2. Cryptographically verify the signed AttachTicket fail-closed before any upstream I/O.
    let mut verify_opts = AttachTicketVerifyOptions::at(current_unix_ms());
    if let Some(job_id) = hs.expected_job_id {
        verify_opts = verify_opts.with_job_id(job_id);
    }
    if let Some(kind) = config.expected_kind.or(hs.expected_kind) {
        verify_opts = verify_opts.with_kind(kind);
    }
    if let Some(ref target_addr) = config.expected_target_addr {
        verify_opts = verify_opts.with_target_addr(target_addr.clone());
    }

    let claims: AttachTicketClaims = match verifier.verify(&hs.ticket, &verify_opts) {
        Ok(c) => c,
        Err(TicketError::Expired) => {
            stats.rejected_expired.fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, 401, "attach ticket expired");
            return;
        }
        Err(TicketError::TooLarge) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(
                &mut client,
                hs.mode,
                413,
                "attach ticket exceeds maximum length",
            );
            return;
        }
        Err(TicketError::ClaimMismatch(msg)) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, 403, &msg);
            return;
        }
        Err(err) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, 401, &err.to_string());
            return;
        }
    };

    // Enforce optional tenant_id / session_id / kind assertions.
    if let Some(expected_tenant) = config.expected_tenant_id
        && claims.tenant_id != expected_tenant
    {
        stats
            .rejected_invalid_ticket
            .fetch_add(1, Ordering::Release);
        write_error_response(&mut client, hs.mode, 403, "attach ticket tenant mismatch");
        return;
    }
    if let Some(expected_sid) = hs.expected_session_id
        && claims.session_id != expected_sid
    {
        stats
            .rejected_invalid_ticket
            .fetch_add(1, Ordering::Release);
        write_error_response(
            &mut client,
            hs.mode,
            403,
            "attach ticket session_id mismatch",
        );
        return;
    }
    if let Some(client_kind) = hs.expected_kind
        && claims.kind != client_kind
    {
        stats
            .rejected_invalid_ticket
            .fetch_add(1, Ordering::Release);
        write_error_response(&mut client, hs.mode, 403, "attach ticket kind mismatch");
        return;
    }

    // 3. Resolve sandbox's active placement and enforce placement-epoch fencing.
    let loc = match location_lookup.lookup_location(claims.job_id) {
        LookupResult::Found(l) => l,
        LookupResult::NotFound | LookupResult::Pending => {
            stats.location_misses.fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, 404, "sandbox location unavailable");
            return;
        }
    };

    if (config.strict_epoch_match && claims.epoch != loc.epoch) || claims.epoch.0 < loc.epoch.0 {
        stats.rejected_stale_epoch.fetch_add(1, Ordering::Release);
        stats
            .rejected_invalid_ticket
            .fetch_add(1, Ordering::Release);
        write_error_response(
            &mut client,
            hs.mode,
            409,
            &format!(
                "stale placement epoch: ticket epoch {} != active epoch {}",
                claims.epoch.0, loc.epoch.0
            ),
        );
        return;
    }

    let control_ipv6 = derive_control_ipv6(config.control_prefix_48, claims.job_id);

    // 4. Connect directly to the target worker's warden control endpoint (bypassing rvisor-infra-api).
    let mut upstream = match TcpStream::connect_timeout(&loc.worker_addr, config.connect_timeout) {
        Ok(s) => s,
        Err(_) => {
            stats.upstream_errors.fetch_add(1, Ordering::Release);
            write_error_response(
                &mut client,
                hs.mode,
                502,
                "failed to reach warden control endpoint",
            );
            return;
        }
    };
    let _ = upstream.set_nodelay(true);
    let _ = upstream.set_read_timeout(Some(config.handshake_timeout));
    let _ = upstream.set_write_timeout(Some(config.handshake_timeout));

    // Mint internal ControlAuthToken from verified AttachTicketClaims and open resumable stream.
    let internal_token = ControlAuthToken::sign(
        &config.warden_auth_key,
        claims.session_id,
        claims.job_id,
        claims.tenant_id,
        claims.exp_unix_ms,
        map_ticket_kind(claims.kind),
    );
    let forward_open = ControlFrame::Open {
        token: internal_token,
        client_ack_offset: hs.client_ack_offset,
        client_send_offset: hs.client_send_offset,
    };
    if forward_open.write_to(&mut upstream).is_err() {
        stats.upstream_errors.fetch_add(1, Ordering::Release);
        write_error_response(
            &mut client,
            hs.mode,
            502,
            "failed to send Open to warden control endpoint",
        );
        return;
    }

    let (server_ack_offset, server_send_offset) = match ControlFrame::read_from(&mut upstream) {
        Ok(ControlFrame::OpenAck {
            server_ack_offset,
            server_send_offset,
            ..
        }) => (server_ack_offset, server_send_offset),
        Ok(ControlFrame::Error { code, message }) => {
            stats.upstream_errors.fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, code, &message);
            return;
        }
        Ok(_) | Err(_) => {
            stats.upstream_errors.fetch_add(1, Ordering::Release);
            write_error_response(
                &mut client,
                hs.mode,
                502,
                "invalid OpenAck from warden control endpoint",
            );
            return;
        }
    };

    // 5. Send handshake acceptance response to client.
    match hs.mode {
        AttachHandshakeMode::HttpUpgrade => {
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: rvisor-attach\r\n\
                 Connection: Upgrade\r\n\
                 {RESP_SESSION_ID_HEADER}: {}\r\n\
                 {RESP_SERVER_ACK_OFFSET_HEADER}: {server_ack_offset}\r\n\
                 {RESP_SERVER_SEND_OFFSET_HEADER}: {server_send_offset}\r\n\r\n",
                claims.session_id
            );
            if client.write_all(resp.as_bytes()).is_err() || client.flush().is_err() {
                return;
            }
        }
        AttachHandshakeMode::RawFramed => {
            let ack = ControlFrame::OpenAck {
                session_id: claims.session_id,
                server_ack_offset,
                server_send_offset,
                control_ipv6,
                epoch: loc.epoch,
            };
            if ack.write_to(&mut client).is_err() {
                return;
            }
        }
    }

    // 6. Account accepted session, resumption, and live move cutover metrics.
    stats.accepted.fetch_add(1, Ordering::Release);
    let (was_seen, is_move_cutover) = {
        let mut tr = tracker.lock().unwrap();
        tr.record(claims.session_id, loc.epoch, loc.worker_addr)
    };
    if was_seen || hs.client_ack_offset > 0 || hs.client_send_offset > 0 {
        stats.resumed_sessions.fetch_add(1, Ordering::Release);
    }
    if is_move_cutover {
        stats.move_cutovers.fetch_add(1, Ordering::Release);
    }

    // Forward any pipelined client bytes that arrived right after HTTP `\r\n\r\n`.
    if !hs.leftover.is_empty() {
        if upstream.write_all(&hs.leftover).is_err() {
            return;
        }
        stats
            .bytes_client_to_warden
            .fetch_add(hs.leftover.len() as u64, Ordering::Release);
    }

    // 7. Bidirectional byte-stream relay with bounded buffers and graceful shutdown checks.
    let _ = client.set_read_timeout(Some(RELAY_POLL_SLICE));
    let _ = client.set_write_timeout(Some(config.connect_timeout));
    let _ = upstream.set_read_timeout(Some(RELAY_POLL_SLICE));
    let _ = upstream.set_write_timeout(Some(config.connect_timeout));

    let Ok(mut client_r) = client.try_clone() else {
        return;
    };
    let Ok(mut upstream_w) = upstream.try_clone() else {
        return;
    };

    let stats_c2u = Arc::clone(&stats);
    let stop_c2u = Arc::clone(&stop);
    let session_stop = Arc::new(AtomicBool::new(false));
    let session_stop_c2u = Arc::clone(&session_stop);
    let idle_timeout = config.idle_timeout;

    let c2u = thread::spawn(move || {
        let mut buf = [0u8; 16_384];
        let mut last_io = Instant::now();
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
                    last_io = Instant::now();
                    if upstream_w.write_all(&buf[..n]).is_err() {
                        let _ = client_r.shutdown(Shutdown::Both);
                        break;
                    }
                    stats_c2u
                        .bytes_client_to_warden
                        .fetch_add(n as u64, Ordering::Release);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    if let Some(limit) = idle_timeout
                        && last_io.elapsed() >= limit
                    {
                        let _ = upstream_w.shutdown(Shutdown::Both);
                        let _ = client_r.shutdown(Shutdown::Both);
                        break;
                    }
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
    let mut last_io = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) {
            session_stop.store(true, Ordering::Release);
            let _ = client.shutdown(Shutdown::Both);
            let _ = upstream.shutdown(Shutdown::Both);
            break;
        }
        match upstream.read(&mut buf) {
            Ok(0) => {
                let _ = client.flush();
                let _ = client.shutdown(Shutdown::Write);
                session_stop.store(true, Ordering::Release);
                break;
            }
            Ok(n) => {
                last_io = Instant::now();
                if client.write_all(&buf[..n]).is_err() {
                    session_stop.store(true, Ordering::Release);
                    let _ = upstream.shutdown(Shutdown::Both);
                    break;
                }
                stats
                    .bytes_warden_to_client
                    .fetch_add(n as u64, Ordering::Release);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                if let Some(limit) = idle_timeout
                    && last_io.elapsed() >= limit
                {
                    session_stop.store(true, Ordering::Release);
                    let _ = client.shutdown(Shutdown::Both);
                    let _ = upstream.shutdown(Shutdown::Both);
                    break;
                }
                continue;
            }
            Err(_) => {
                session_stop.store(true, Ordering::Release);
                let _ = client.shutdown(Shutdown::Both);
                break;
            }
        }
    }
    session_stop.store(true, Ordering::Release);
    let _ = c2u.join();
}
