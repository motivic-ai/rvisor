//! Socket listener, accept loop, per-client read loop, and Unix socket helpers.

use std::fs;
use std::io;
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_protocol::RuntimeControlMessage;

use crate::error::{FrameError, error_codes};
use crate::frame::read_frame_cancellable;

use super::dispatch::handle_client_message;
use super::state::{ClientConn, ClientEntry, ClientGuard, LifecycleState, Shared};

const MAX_READ_POLL_SLICE: Duration = Duration::from_millis(100);

pub(super) fn accept_loop(listener: UnixListener, shared: Arc<Shared>) {
    let mut idle_polls: u32 = 0;

    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                idle_polls = 0;
                reap_finished_threads(&shared);
                handle_accepted_stream(stream, &shared);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if idle_polls.is_multiple_of(16) {
                    reap_finished_threads(&shared);
                }

                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }

                // Poll quickly during initial cold boot or right after activity, then
                // back off to 10ms while quiescent. Wakes immediately on shutdown.
                let wait = if idle_polls < 50 {
                    idle_polls += 1;
                    Duration::from_millis(1)
                } else {
                    Duration::from_millis(10)
                };

                let (guard, _) = shared
                    .shutdown_cvar
                    .wait_timeout(guard, wait)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = shared
                    .shutdown_cvar
                    .wait_timeout(guard, Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
        }
    }
}

fn reap_finished_threads(shared: &Shared) {
    let finished: Vec<JoinHandle<()>> = {
        let mut threads = shared.threads.lock().unwrap_or_else(|e| e.into_inner());
        let mut done = Vec::new();
        let mut i = 0;
        while i < threads.handles.len() {
            if threads.handles[i].is_finished() {
                done.push(threads.handles.swap_remove(i));
            } else {
                i += 1;
            }
        }
        done
    };

    for handle in finished {
        let _ = handle.join();
    }
}

fn handle_accepted_stream(stream: UnixStream, shared: &Arc<Shared>) {
    // Fail closed on Linux if the connecting peer's effective UID does not match ours.
    if !verify_peer_uid(&stream) {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    // Ensure blocking mode (accepted sockets inherit O_NONBLOCK on some Unix platforms).
    if stream.set_nonblocking(false).is_err() {
        return;
    }

    let read_slice = shared
        .config
        .frame_read_timeout
        .min(MAX_READ_POLL_SLICE)
        .max(Duration::from_millis(1));
    let write_timeout = shared.config.write_timeout.max(Duration::from_millis(1));

    if stream.set_read_timeout(Some(read_slice)).is_err() {
        return;
    }
    if stream.set_write_timeout(Some(write_timeout)).is_err() {
        return;
    }
    if let Some(bytes) = shared.config.send_buffer_size
        && !set_send_buffer_size(&stream, bytes)
    {
        return;
    }

    let Ok(write_stream) = stream.try_clone() else {
        return;
    };

    let (client_id, conn) = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown {
            return;
        }
        if state.clients.len() >= shared.config.max_clients {
            drop(state);
            let conn = ClientConn::new(write_stream);
            let _ = conn.send_error(
                0,
                error_codes::TOO_MANY_CLIENTS,
                "too many concurrent control clients",
            );
            conn.shutdown();
            return;
        }

        let client_id = state.next_client_id;
        state.next_client_id += 1;
        let conn = Arc::new(ClientConn::new(write_stream));
        state.clients.insert(
            client_id,
            ClientEntry {
                conn: Arc::clone(&conn),
                exited_sent: false,
                guest_ready_sent: false,
                spoke: false,
            },
        );
        (client_id, conn)
    };

    let thread_shared = Arc::clone(shared);
    let thread_conn = Arc::clone(&conn);
    match thread::Builder::new()
        .name(format!("warden-ctrl-c{client_id}"))
        .spawn(move || connection_loop(client_id, stream, thread_conn, thread_shared))
    {
        Ok(handle) => {
            let mut threads = shared.threads.lock().unwrap_or_else(|e| e.into_inner());
            threads.handles.push(handle);
        }
        Err(_) => {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.clients.remove(&client_id);
        }
    }
}

fn connection_loop(
    client_id: u64,
    mut read_stream: UnixStream,
    conn: Arc<ClientConn>,
    shared: Arc<Shared>,
) {
    let _guard = ClientGuard {
        client_id,
        shared: Arc::clone(&shared),
    };

    loop {
        match read_frame_cancellable(
            &mut read_stream,
            shared.config.max_payload_len,
            shared.config.frame_read_timeout,
            || shared.is_shutdown(),
        ) {
            Ok(None) => break,
            Ok(Some((header, msg))) => {
                if !handle_client_message(client_id, header, msg, &conn, &shared)
                    || !mark_spoke(client_id, &conn, &shared)
                {
                    break;
                }
            }
            Err(FrameError::Io(_)) => break,
            Err(err) => {
                let send_ok = conn
                    .send_error(err.correlation_id(), err.protocol_code(), err.to_string())
                    .is_ok();
                if !send_ok || !err.framing_intact() {
                    break;
                }
            }
        }
    }
}

/// Make a client whose frame was just handled eligible for `GuestReady`, and send it the one
/// it missed if the guest was ready first. Runs after the handler, so an answer the handler
/// writes comes first; a result delivered later does not hold `GuestReady` back.
fn mark_spoke(client_id: u64, conn: &ClientConn, shared: &Shared) -> bool {
    let frame = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let ready = matches!(state.lifecycle, LifecycleState::Running) && state.guest_ready;
        let Some(entry) = state.clients.get_mut(&client_id) else {
            return true;
        };
        entry.spoke = true;
        if !ready || entry.guest_ready_sent {
            return true;
        }
        entry.guest_ready_sent = true;
        RuntimeControlMessage::GuestReady.encode_frame(0)
    };
    frame.is_ok_and(|frame| conn.send_guest_ready_frame(&frame).is_ok())
}

/// Bind `socket_path`, unlinking a stale (unconnected) Unix socket left behind by a
/// crashed process while refusing to disturb an actively listening socket or non-socket file.
pub(super) fn bind_unix_listener(socket_path: &Path) -> io::Result<UnixListener> {
    match UnixListener::bind(socket_path) {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            let is_socket = fs::symlink_metadata(socket_path)
                .map(|m| m.file_type().is_socket())
                .unwrap_or(false);
            if !is_socket {
                return Err(err);
            }
            match UnixStream::connect(socket_path) {
                Ok(_) => Err(err),
                Err(probe_err) if probe_err.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(socket_path)?;
                    UnixListener::bind(socket_path)
                }
                Err(_) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

/// Verify via `SO_PEERCRED` on Linux that the connecting peer runs under the same
/// effective UID as this warden process (fail closed).
#[cfg(target_os = "linux")]
fn verify_peer_uid(stream: &UnixStream) -> bool {
    let Ok(peer) = rustix::net::sockopt::socket_peercred(stream) else {
        return false;
    };
    peer.uid == rustix::process::geteuid()
}

#[cfg(not(target_os = "linux"))]
fn verify_peer_uid(_stream: &UnixStream) -> bool {
    true
}

/// Apply `SO_SNDBUF` on Linux for an accepted client stream.
#[cfg(target_os = "linux")]
fn set_send_buffer_size(stream: &UnixStream, bytes: usize) -> bool {
    rustix::net::sockopt::set_socket_send_buffer_size(stream, bytes).is_ok()
}

#[cfg(not(target_os = "linux"))]
fn set_send_buffer_size(_stream: &UnixStream, _bytes: usize) -> bool {
    true
}
