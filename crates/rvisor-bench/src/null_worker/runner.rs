use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{FrameHeader, JoinRequest, MAX_FRAME_PAYLOAD_LEN, WorkerMessage};

use super::{Diagnostics, FrameTotals, NullWorkerConfig, NullWorkerState, OutboundFrame, optional};

/// Maximum concurrent direct inbound peer connections accepted on `--listen`.
const MAX_DIRECT_PEERS: usize = 64;
/// Read/write timeout applied to direct inbound `--listen` peer connections.
const DIRECT_PEER_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval for the non-blocking `--listen` accept loop.
const DIRECT_ACCEPT_POLL: Duration = Duration::from_millis(10);

enum InboundEvent {
    Frame(FrameHeader, WorkerMessage, Instant),
    DirectRpc {
        hdr: FrameHeader,
        msg: WorkerMessage,
        reply_tx: mpsc::SyncSender<Vec<OutboundFrame>>,
    },
    Disconnected,
}

fn is_direct_rpc_reply(msg: &WorkerMessage) -> bool {
    matches!(
        msg,
        WorkerMessage::TerminateResponse(_)
            | WorkerMessage::ExecResponse(_)
            | WorkerMessage::ExecHandleResponse(_)
            | WorkerMessage::CancelResponse(_)
            | WorkerMessage::DrainResponse(_)
            | WorkerMessage::SpawnAdmitReply(_)
    )
}

pub(super) fn log_line(
    stderr: &mut impl Write,
    worker: impl fmt::Display,
    elapsed: Duration,
    message: impl fmt::Display,
) {
    let _ = writeln!(
        stderr,
        "null-worker {worker}: t_ms={} {message}",
        elapsed.as_millis()
    );
}

pub(super) fn log_diagnostics(
    stderr: &mut impl Write,
    state: &mut NullWorkerState,
    elapsed: Duration,
) {
    for line in state.diagnostics.lines.drain(..) {
        log_line(stderr, state.worker_id, elapsed, line);
    }
}

/// Connect to the control plane, join, and serve control and direct RPCs until disconnect.
pub fn run_null_worker(config: NullWorkerConfig) -> Result<(), String> {
    run_null_worker_with_shutdown(config, || Ok(Arc::default()))
}

/// Obtain the caller's shutdown flag after the control plane accepts the join.
pub fn run_null_worker_with_shutdown(
    config: NullWorkerConfig,
    on_join: impl FnOnce() -> Result<Arc<AtomicUsize>, String>,
) -> Result<(), String> {
    run_null_worker_with_stderr(config, &mut io::stderr(), on_join, || {})
}

pub(super) fn run_null_worker_with_stderr(
    config: NullWorkerConfig,
    stderr: &mut impl Write,
    on_join: impl FnOnce() -> Result<Arc<AtomicUsize>, String>,
    reader_finished: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    let started = Instant::now();
    // Bind our advertised listen socket first so `--listen 127.0.0.1:0` resolves
    // to a real ephemeral address and serves direct worker RPCs while running.
    let listener = TcpListener::bind(&config.listen_addr)
        .map_err(|e| format!("bind listen address `{}`: {e}", config.listen_addr))?;
    let bound_listen = listener
        .local_addr()
        .map_err(|e| format!("read bound listen address: {e}"))?
        .to_string();
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set nonblocking on listen socket: {e}"))?;

    let mut stream = TcpStream::connect(&config.control_plane)
        .map_err(|e| format!("connect control plane `{}`: {e}", config.control_plane))?;
    stream
        .set_nodelay(true)
        .map_err(|e| format!("set TCP_NODELAY: {e}"))?;

    // 1. One-round-trip join.
    let join_start = Instant::now();
    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: config.identity.clone(),
        listen_addr: bound_listen.clone(),
        tunnel_addr: String::new(),
        probe: config.host_probe(),
    });
    write_frame(&mut stream, 1, &join_req).map_err(|e| format!("send JoinRequest: {e}"))?;

    let join_resp =
        match read_frame_or_eof(&mut stream).map_err(|e| format!("read JoinResponse: {e}"))? {
            Some((_, WorkerMessage::JoinResponse(resp))) => resp,
            Some((_, other)) => {
                return Err(format!(
                    "expected JoinResponse from control plane, got {other:?}"
                ));
            }
            None => {
                let elapsed = started.elapsed();
                log_line(
                    stderr,
                    "unassigned",
                    elapsed,
                    "exit path=closed_before_join active_jobs=0 error=- sent_frames=0",
                );
                Diagnostics::default().log_totals(stderr, "unassigned", elapsed);
                log_line(stderr, "unassigned", elapsed, FrameTotals::default());
                return Ok(());
            }
        };

    let mut state = NullWorkerState::new_at(config, bound_listen, &join_resp, join_start)?;
    let signal = on_join()?;
    let joined = Instant::now();
    log_line(
        stderr,
        state.worker_id,
        joined - started,
        format_args!(
            "join lease_term={} duration_ms={} margin_ms={}",
            state.lease_term.0, state.lease_duration_ms, state.fence_margin_ms,
        ),
    );
    if state.self_fenced {
        state.record_self_fence("invalid_window", joined);
        log_diagnostics(stderr, &mut state, joined - started);
    }
    let negotiated_protocol_version = state.negotiated_protocol_version();

    // 2. Spawn dedicated control-plane reader thread and direct `--listen` accept thread.
    let mut read_stream = stream
        .try_clone()
        .map_err(|e| format!("clone control-plane socket: {e}"))?;
    let interrupt_stream = stream
        .try_clone()
        .map_err(|e| format!("clone control-plane socket: {e}"))?;
    let (tx, rx) = mpsc::channel::<InboundEvent>();
    let cp_tx = tx.clone();
    let backlog = Arc::new(AtomicUsize::new(0));
    let read_backlog = Arc::clone(&backlog);
    let reader = thread::spawn(move || {
        let error = loop {
            match read_frame_or_eof(&mut read_stream) {
                Ok(Some((hdr, msg))) => {
                    read_backlog.fetch_add(1, AtomicOrdering::Relaxed);
                    let event = InboundEvent::Frame(hdr, msg, Instant::now());
                    if cp_tx.send(event).is_err() {
                        break None;
                    }
                }
                Ok(None) => break None,
                Err(e) => break Some(e),
            }
        };
        let _ = cp_tx.send(InboundEvent::Disconnected);
        reader_finished();
        error
    });

    let stop_listener = Arc::new(AtomicBool::new(false));
    let stop_listener_clone = Arc::clone(&stop_listener);
    let listener_signal = Arc::clone(&signal);
    let direct_tx = tx;
    let accept_thread = thread::spawn(move || {
        run_direct_listener(
            listener,
            direct_tx,
            stop_listener_clone,
            listener_signal,
            interrupt_stream,
        );
    });

    // 3. Main actor / timer loop.
    let mut out = Vec::with_capacity(16);
    let mut direct_scratch = Vec::with_capacity(8);
    let mut write_buf = Vec::with_capacity(512);
    let (path, io_result) = loop {
        if signal.load(AtomicOrdering::Relaxed) != 0 {
            break ("signal", Ok(()));
        }
        let now = Instant::now();
        state.poll_timers(now, &mut out);
        state.note_sent(&out);
        let result = flush_outbound(
            &mut stream,
            negotiated_protocol_version,
            &mut out,
            &mut write_buf,
        );
        log_diagnostics(stderr, &mut state, now - started);
        if let Err(e) = result {
            break ("timer_write", Err(e));
        }

        let event = match state.next_timer_deadline() {
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(ev) => ev,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break ("inbound_closed", Ok(())),
                }
            }
            None => match rx.recv() {
                Ok(ev) => ev,
                Err(_) => break ("inbound_closed", Ok(())),
            },
        };

        let now = Instant::now();
        let path = match event {
            InboundEvent::Frame(hdr, msg, read_at) => {
                let behind = backlog.fetch_sub(1, AtomicOrdering::Relaxed) - 1;
                state.note_inbound(now.saturating_duration_since(read_at), behind);
                state.handle_message(hdr, msg, now, &mut out);
                "control_reply_write"
            }
            InboundEvent::DirectRpc { hdr, msg, reply_tx } => {
                direct_scratch.clear();
                state.handle_message(hdr, msg, now, &mut direct_scratch);
                let mut direct_replies = Vec::with_capacity(direct_scratch.len());
                for frame in direct_scratch.drain(..) {
                    if is_direct_rpc_reply(&frame.message) {
                        direct_replies.push(frame);
                    } else {
                        out.push(frame);
                    }
                }
                let _ = reply_tx.send(direct_replies);
                "direct_rpc_control_write"
            }
            InboundEvent::Disconnected => break ("control_closed", Ok(())),
        };
        state.note_sent(&out);
        let result = flush_outbound(
            &mut stream,
            negotiated_protocol_version,
            &mut out,
            &mut write_buf,
        );
        log_diagnostics(stderr, &mut state, now - started);
        if let Err(e) = result {
            break (path, Err(e));
        }
    };
    let _ = stream.shutdown(Shutdown::Both);
    let (path, io_result) = match reader.join() {
        Ok(Some(e)) if io_result.is_ok() || e.kind() == ErrorKind::InvalidData => {
            ("control_read", Err(e))
        }
        _ => (path, io_result),
    };
    // Socket shutdown in the listener can wake either a blocked write or the control reader.
    #[cfg(unix)]
    let (path, io_result) = stop_outcome(path, io_result, signal.load(AtomicOrdering::Relaxed));
    let elapsed = started.elapsed();
    log_line(
        stderr,
        state.worker_id,
        elapsed,
        format_args!(
            "exit path={path} active_jobs={} error={} sent_frames={}",
            state.active.len(),
            optional(io_result.as_ref().err()),
            state.sent_frames,
        ),
    );
    state
        .diagnostics
        .log_totals(stderr, state.worker_id, elapsed);
    log_line(stderr, state.worker_id, elapsed, &state.frames);
    let result = match io_result {
        Err(e) if path == "control_read" => Err(format!("read control-plane frame: {e}")),
        Err(e) if !is_disconnect_err(&e) => Err(format!("write control-plane frame: {e}")),
        _ => Ok(()),
    };

    stop_listener.store(true, AtomicOrdering::Release);
    // Drop `rx` before joining listener/peers so any in-flight `DirectRpc` waiting
    // on `reply_rx` disconnects immediately instead of waiting for DIRECT_PEER_TIMEOUT.
    drop(rx);
    let _ = accept_thread.join();
    result
}

fn reap_finished_peers(peers: &mut Vec<(TcpStream, thread::JoinHandle<()>)>) {
    let mut i = 0;
    while i < peers.len() {
        if peers[i].1.is_finished() {
            let (_, handle) = peers.swap_remove(i);
            let _ = handle.join();
        } else {
            i += 1;
        }
    }
}

fn run_direct_listener(
    listener: TcpListener,
    tx: mpsc::Sender<InboundEvent>,
    stop: Arc<AtomicBool>,
    signal: Arc<AtomicUsize>,
    control: TcpStream,
) {
    let mut peers: Vec<(TcpStream, thread::JoinHandle<()>)> = Vec::new();
    while !stop.load(AtomicOrdering::Acquire) {
        if signal.load(AtomicOrdering::Relaxed) != 0 {
            let _ = control.shutdown(Shutdown::Both);
            break;
        }
        reap_finished_peers(&mut peers);
        match listener.accept() {
            Ok((peer, _)) => {
                if peers.len() >= MAX_DIRECT_PEERS {
                    let _ = peer.shutdown(Shutdown::Both);
                    continue;
                }
                let Ok(shutdown_clone) = peer.try_clone() else {
                    let _ = peer.shutdown(Shutdown::Both);
                    continue;
                };
                let peer_tx = tx.clone();
                match thread::Builder::new()
                    .name("null-worker-peer".to_owned())
                    .spawn(move || handle_direct_peer(peer, peer_tx))
                {
                    Ok(handle) => peers.push((shutdown_clone, handle)),
                    Err(_) => {
                        let _ = shutdown_clone.shutdown(Shutdown::Both);
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(DIRECT_ACCEPT_POLL);
            }
            Err(_) => {
                // Transient accept errors (e.g. ConnectionAborted/EMFILE) must not
                // permanently kill the `--listen` RPC endpoint.
                thread::sleep(DIRECT_ACCEPT_POLL);
            }
        }
    }

    for (sock, _) in &peers {
        let _ = sock.shutdown(Shutdown::Both);
    }
    for (_, handle) in peers {
        let _ = handle.join();
    }
}

fn handle_direct_peer(mut peer: TcpStream, tx: mpsc::Sender<InboundEvent>) {
    if peer.set_nonblocking(false).is_err()
        || peer.set_read_timeout(Some(DIRECT_PEER_TIMEOUT)).is_err()
        || peer.set_write_timeout(Some(DIRECT_PEER_TIMEOUT)).is_err()
    {
        return;
    }
    let _ = peer.set_nodelay(true);

    let mut write_buf = Vec::with_capacity(128);
    while let Ok(Some((hdr, msg))) = read_frame_or_eof(&mut peer) {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Vec<OutboundFrame>>(1);
        if tx
            .send(InboundEvent::DirectRpc { hdr, msg, reply_tx })
            .is_err()
        {
            break;
        }
        let mut replies = match reply_rx.recv_timeout(DIRECT_PEER_TIMEOUT) {
            Ok(r) => r,
            Err(_) => break,
        };
        if flush_outbound(&mut peer, hdr.version, &mut replies, &mut write_buf).is_err() {
            break;
        }
    }
}

pub(super) fn flush_outbound(
    stream: &mut TcpStream,
    protocol_version: u16,
    out: &mut Vec<OutboundFrame>,
    write_buf: &mut Vec<u8>,
) -> io::Result<()> {
    if out.is_empty() {
        return Ok(());
    }
    write_buf.clear();
    for frame in out.drain(..) {
        let encoded = frame
            .message
            .encode_frame_with_version(protocol_version, frame.correlation_id)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        write_buf.extend_from_slice(&encoded);
    }
    stream.write_all(write_buf)
}

pub(super) fn write_frame(
    stream: &mut TcpStream,
    correlation_id: u64,
    msg: &WorkerMessage,
) -> io::Result<()> {
    let encoded = msg
        .encode_frame(correlation_id)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    stream.write_all(&encoded)
}

/// Read one complete `WorkerMessage` frame from `stream`, returning `Ok(None)` on
/// clean EOF or peer disconnect at a frame boundary.
pub fn read_frame_or_eof(
    stream: &mut TcpStream,
) -> io::Result<Option<(FrameHeader, WorkerMessage)>> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read = 0usize;
    while read < hdr_buf.len() {
        match stream.read(&mut hdr_buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "truncated frame header",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if read == 0 && is_disconnect_err(&e) => return Ok(None),
            Err(e) => return Err(e),
        }
    }

    let hdr = FrameHeader::decode_worker(&hdr_buf)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let payload_len = hdr.payload_len as usize;
    let max_payload = MAX_FRAME_PAYLOAD_LEN as usize;
    if payload_len > max_payload {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame payload_len {payload_len} exceeds max {max_payload}"),
        ));
    }

    let mut payload = vec![0u8; payload_len];
    stream.read_exact(&mut payload)?;
    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some((hdr, msg)))
}

#[cfg(unix)]
pub(super) fn stop_outcome(
    path: &'static str,
    io_result: io::Result<()>,
    flag: usize,
) -> (&'static str, io::Result<()>) {
    const SIGTERM: usize = signal_hook::consts::SIGTERM as usize;
    const SIGINT: usize = signal_hook::consts::SIGINT as usize;
    let from_shutdown = io_result.as_ref().err().is_none_or(|e| {
        is_disconnect_err(e) || matches!(e.kind(), ErrorKind::WriteZero | ErrorKind::NotConnected)
    });
    match flag {
        0 => (path, io_result),
        _ if !from_shutdown => (path, io_result),
        SIGTERM => ("sigterm", Ok(())),
        SIGINT => ("sigint", Ok(())),
        _ => ("signal", Ok(())),
    }
}

pub(super) fn is_disconnect_err(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
    )
}

pub(super) fn min_opt_instant(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

pub(super) fn remaining_ms(deadline: Option<Instant>, now: Instant) -> u64 {
    let Some(dl) = deadline else {
        return 0;
    };
    u64::try_from(dl.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX)
}
