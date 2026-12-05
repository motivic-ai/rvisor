//! Inbound TCP/mTLS accept loop and RVSP / RVSC protocol multiplexing.

use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Instant;

use rvisor_infra_log::rpc::CONTROL_FRAME_MAGIC;
use rvisor_infra_log::{handle_control_stream, handle_control_stream_mtls};
use rvisor_infra_svid::SvidRoleKind;
use rvisor_protocol::FRAME_MAGIC;

use crate::mtls::SchedulerMtlsListener;
use crate::wire::{ACTIVE_FRAME_DEADLINE, HANDSHAKE_TIMEOUT, WorkerIo, read_leading_magic};

use super::ACCEPT_POLL_SLEEP;
use super::session::handle_worker_connection;
use super::shared::{ConnSlotGuard, SchedulerShared, SocketRegistryGuard};

pub(super) enum AcceptListener {
    Plain(TcpListener),
    Mtls(Arc<SchedulerMtlsListener>),
}

impl AcceptListener {
    pub(super) fn tcp_listener(&self) -> &TcpListener {
        match self {
            Self::Plain(listener) => listener,
            Self::Mtls(mtls) => mtls.listener(),
        }
    }

    pub(super) fn mtls(&self) -> Option<Arc<SchedulerMtlsListener>> {
        match self {
            Self::Plain(_) => None,
            Self::Mtls(mtls) => Some(Arc::clone(mtls)),
        }
    }
}

pub(super) fn run_accept_loop(listener: AcceptListener, shared: Arc<SchedulerShared>) {
    while !shared.is_shutdown() {
        match listener.tcp_listener().accept() {
            Ok((stream, _peer)) => {
                if shared.is_shutdown() {
                    break;
                }
                let (lock, _) = &*shared.active_connections;
                let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *count >= shared.max_connections {
                    drop(count);
                    drop(stream);
                    continue;
                }
                *count += 1;
                drop(count);

                let conn_shared = Arc::clone(&shared);
                let conn_slots = Arc::clone(&shared.active_connections);
                let conn_mtls = listener.mtls();
                let spawn_res = thread::Builder::new()
                    .name("rvisor-sched-conn".into())
                    .spawn(move || {
                        let _slot = ConnSlotGuard {
                            active_connections: conn_slots,
                        };
                        handle_accepted_stream_with_mtls(stream, conn_mtls, conn_shared);
                    });
                if spawn_res.is_err() {
                    let (lock, cv) = &*shared.active_connections;
                    let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *count = count.saturating_sub(1);
                    cv.notify_all();
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_SLEEP);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                if shared.is_shutdown() {
                    break;
                }
                thread::sleep(ACCEPT_POLL_SLEEP);
            }
        }
    }
}

#[cfg(test)]
pub(super) fn handle_accepted_stream(tcp: TcpStream, shared: Arc<SchedulerShared>) {
    handle_accepted_stream_with_mtls(tcp, None, shared);
}

pub(super) fn handle_accepted_stream_with_mtls(
    tcp: TcpStream,
    mtls: Option<Arc<SchedulerMtlsListener>>,
    shared: Arc<SchedulerShared>,
) {
    if tcp.set_nonblocking(false).is_err() {
        return;
    }
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_write_timeout(Some(ACTIVE_FRAME_DEADLINE));

    // Register socket immediately so `stop_shared()` can shut down silent or stalled
    // pre-handshake (including TLS 1.3 handshake) and RVSC peers cleanly.
    let sock_id = shared.next_sock_id.fetch_add(1, Ordering::Relaxed);
    let Ok(reg_clone) = tcp.try_clone() else {
        return;
    };
    {
        let mut sockets = shared
            .open_sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sockets.insert(sock_id, reg_clone);
    }
    let _sock_guard = SocketRegistryGuard {
        sock_id,
        shared: Arc::clone(&shared),
    };

    if shared.is_shutdown() {
        return;
    }

    let (mut stream, verified_peer) = match mtls {
        Some(ref mtls_listener) => match mtls_listener.accept_stream(tcp) {
            Ok((tls_stream, peer)) => (WorkerIo::Mtls(Box::new(tls_stream)), Some(peer)),
            Err(_) => return,
        },
        None => (WorkerIo::Plain(tcp), None),
    };

    if shared.is_shutdown() {
        return;
    }

    let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let Ok(Some(magic)) = read_leading_magic(&mut stream, &shared.stop, Some(handshake_deadline))
    else {
        return;
    };

    if magic == FRAME_MAGIC {
        if let Some(peer) = &verified_peer
            && peer.role != SvidRoleKind::Worker
        {
            return;
        }
        let peer_spiffe_uri = verified_peer.map(|peer| peer.spiffe_uri);
        handle_worker_connection(stream, shared, handshake_deadline, peer_spiffe_uri);
    } else if magic == CONTROL_FRAME_MAGIC
        && let Some(shared_log) = shared.log.embedded()
    {
        if let Some(peer) = &verified_peer
            && !matches!(
                peer.role,
                SvidRoleKind::Api
                    | SvidRoleKind::Scheduler
                    | SvidRoleKind::Autoscaler
                    | SvidRoleKind::Log
            )
        {
            return;
        }
        match stream {
            WorkerIo::Plain(plain_tcp) => {
                let _ = handle_control_stream(plain_tcp, true, shared_log);
            }
            WorkerIo::Mtls(tls_stream) => {
                let _ = handle_control_stream_mtls(*tls_stream, true, shared_log);
            }
        }
    }
    // In standalone `--log` mode or on unrecognized magic, drop stream cleanly.
}
