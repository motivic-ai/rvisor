//! Inbound `--listen` TCP/mTLS accept loop and worker protocol dispatch loop.

use std::io::{self, ErrorKind, Read};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_svid::{MtlsClientStream, MtlsServerStream, SvidRoleKind};
use rvisor_protocol::{
    BlobId, MaintenanceNoticeResponse, MaintenanceNoticeStatus, PlacementEpoch, SnapshotParts,
    SnapshotResponse, SnapshotStatus, TerminateResponse, TerminateStatus, WorkerJobSeriesPoint,
    WorkerJobSeriesRequest, WorkerJobSeriesResponse, WorkerJobSeriesStatus, WorkerMessage,
};

use crate::job_series::SeriesRead;

use crate::mtls::WorkerMtlsListener;
use crate::wire::{FrameWriter, SharedMtlsReader, SharedMtlsStream, read_worker_frame};

use super::exec;
use super::exec_handle;
use super::exit_outbox::handle_exit_ack;
use super::fs_proxy;
use super::lifecycle::{
    handle_cancel_request, handle_console_attach, handle_console_read, handle_drain_request,
    handle_lease_renew_response, handle_maintenance_notice_request, handle_terminate_request,
};
use super::shared::WorkerShared;
use super::snapshot::handle_snapshot_request;
use super::spawn::handle_spawn_batch;
use super::{
    INBOUND_PEER_READ_TIMEOUT, INBOUND_PEER_WRITE_TIMEOUT, LISTENER_IDLE_POLL, MAX_INBOUND_PEERS,
};

pub(super) fn run_inbound_listener(
    listener: TcpListener,
    mtls_listener: Option<Arc<WorkerMtlsListener>>,
    shared: Arc<WorkerShared>,
    protocol_version: u16,
) {
    let mut peers: Vec<(TcpStream, JoinHandle<()>)> = Vec::new();
    let mut next_peer_id: u64 = 0;

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((stream, addr)) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                let plain_peer = inbound_peer(addr);
                reap_finished_peers(&mut peers);
                if peers.len() >= MAX_INBOUND_PEERS {
                    // Enforce bounded concurrency by dropping excess connections cleanly.
                    let _ = socket2::SockRef::from(&stream).set_linger(Some(Duration::ZERO));
                    drop(stream);
                    continue;
                }
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(INBOUND_PEER_READ_TIMEOUT));
                let _ = stream.set_write_timeout(Some(INBOUND_PEER_WRITE_TIMEOUT));
                let Ok(shutdown_handle) = stream.try_clone() else {
                    continue;
                };
                let conn_shared = Arc::clone(&shared);
                let conn_mtls = mtls_listener.clone();
                next_peer_id = next_peer_id.wrapping_add(1);
                if let Ok(handle) = thread::Builder::new()
                    .name(format!("worker-peer-{next_peer_id}"))
                    .spawn(move || {
                        if let Some(mtls) = conn_mtls {
                            let Ok((mtls_stream, peer_svid)) = mtls.accept_control_stream(stream)
                            else {
                                return;
                            };
                            let Ok(role) = peer_svid.role() else {
                                return;
                            };
                            let Ok(shared_mtls) = SharedMtlsStream::new(mtls_stream) else {
                                return;
                            };
                            let peer_writer = Arc::new(FrameWriter::with_mtls_server(
                                Arc::clone(&shared_mtls),
                                protocol_version,
                            ));
                            let _ = run_connection_loop(
                                ConnectionReader::MtlsServer(SharedMtlsReader::new(shared_mtls)),
                                peer_writer,
                                conn_shared,
                                Peer::Mtls(role.kind()),
                            );
                        } else {
                            let Ok(write_half) = stream.try_clone() else {
                                return;
                            };
                            let peer_writer = Arc::new(FrameWriter::with_protocol_version(
                                write_half,
                                protocol_version,
                            ));
                            let _ = run_connection_loop(
                                ConnectionReader::Plain(stream),
                                peer_writer,
                                conn_shared,
                                plain_peer,
                            );
                        }
                    })
                {
                    peers.push((shutdown_handle, handle));
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                reap_finished_peers(&mut peers);
                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = shared
                    .shutdown_cv
                    .wait_timeout(guard, LISTENER_IDLE_POLL)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = shared
                    .shutdown_cv
                    .wait_timeout(guard, LISTENER_IDLE_POLL)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
        }
    }

    // Shut down all active peer sockets so blocked reads or handshakes wake immediately, then join.
    for (sock, _) in &peers {
        let _ = sock.shutdown(Shutdown::Both);
    }
    for (_, handle) in peers {
        let _ = handle.join();
    }
}

fn reap_finished_peers(peers: &mut Vec<(TcpStream, JoinHandle<()>)>) {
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

/// Who sent a frame: the control-plane session the worker opened, an mTLS 1.3
/// authenticated inbound `--listen` peer, or a plaintext inbound `--listen` peer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum Peer {
    ControlPlane,
    Mtls(SvidRoleKind),
    Loopback,
    Remote,
}

pub(super) enum ConnectionReader {
    Plain(TcpStream),
    MtlsClient(SharedMtlsReader<MtlsClientStream>),
    MtlsServer(SharedMtlsReader<MtlsServerStream>),
}

impl ConnectionReader {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Plain(s) => s.peer_addr(),
            Self::MtlsClient(s) => s.shared().raw_tcp().peer_addr(),
            Self::MtlsServer(s) => s.shared().raw_tcp().peer_addr(),
        }
    }

    pub(super) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_read_timeout(timeout),
            Self::MtlsClient(s) => s.shared().raw_tcp().set_read_timeout(timeout),
            Self::MtlsServer(s) => s.shared().raw_tcp().set_read_timeout(timeout),
        }
    }
}

impl Read for ConnectionReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::MtlsClient(s) => s.read(buf),
            Self::MtlsServer(s) => s.read(buf),
        }
    }
}

pub(super) fn inbound_peer(addr: SocketAddr) -> Peer {
    if addr.ip().to_canonical().is_loopback() {
        Peer::Loopback
    } else {
        Peer::Remote
    }
}

fn maintenance_notice_authorized(shared: &WorkerShared, peer: Peer) -> bool {
    match peer {
        Peer::ControlPlane => true,
        Peer::Mtls(SvidRoleKind::Api | SvidRoleKind::Scheduler) => true,
        Peer::Loopback => shared.peer_key.is_none(),
        Peer::Mtls(_) | Peer::Remote => false,
    }
}

pub(super) fn run_connection_loop(
    mut stream: ConnectionReader,
    writer: Arc<FrameWriter>,
    shared: Arc<WorkerShared>,
    peer: Peer,
) -> io::Result<()> {
    let is_inbound_peer = peer != Peer::ControlPlane;
    let peer_addr = stream.peer_addr().ok();
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        let frame = match read_worker_frame(&mut stream) {
            Ok(Some(f)) => f,
            Ok(None) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::BrokenPipe
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::UnexpectedEof
                ) =>
            {
                return Ok(());
            }
            Err(e)
                if is_inbound_peer
                    && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return Ok(());
            }
            Err(e) => return Err(e),
        };

        let (hdr, msg) = frame;
        // An inbound `--listen` peer may deliver only what the API/Edge/Scheduler sends
        // there: direct terminate, snapshot, exec, and console requests (gated by mTLS
        // SPIFFE role when `--tls-*` is enabled, or `peer_auth` otherwise). Everything
        // else arrives on the outbound control-plane session the worker opened itself.
        if is_inbound_peer
            && !matches!(
                msg,
                WorkerMessage::TerminateRequest(_)
                    | WorkerMessage::AuthenticatedTerminateRequest(_)
                    | WorkerMessage::SnapshotRequest(_)
                    | WorkerMessage::AuthenticatedSnapshotRequest(_)
                    | WorkerMessage::ConsoleAttachRequest(_)
                    | WorkerMessage::ConsoleReadRequest(_)
                    | WorkerMessage::ExecRequest(_)
                    | WorkerMessage::ExecHandleRequest(_)
                    | WorkerMessage::FsRequest(_)
                    | WorkerMessage::JobSeriesRequest(_)
                    | WorkerMessage::MaintenanceNoticeRequest(_)
            )
        {
            continue;
        }
        let exec_authorized = is_inbound_peer
            && matches!(
                msg,
                WorkerMessage::ExecRequest(_) | WorkerMessage::ExecHandleRequest(_)
            )
            && shared.inbound_peer_authorized(peer, peer_addr, &msg);
        let fs_authorized = is_inbound_peer
            && matches!(msg, WorkerMessage::FsRequest(_))
            && shared.inbound_peer_authorized(peer, peer_addr, &msg);
        match msg {
            WorkerMessage::ExecRequest(req) if is_inbound_peer => {
                let job_id = req.job_id;
                let response = rvisor_protocol::WorkerExecResponse {
                    job_id,
                    result: exec::run(&shared, req, exec_authorized),
                };
                return writer.send_with_version(
                    rvisor_protocol::PROTOCOL_VERSION,
                    &WorkerMessage::ExecResponse(response),
                    hdr.correlation_id,
                );
            }
            WorkerMessage::ExecHandleRequest(req) if is_inbound_peer => {
                return exec_handle::handle(
                    &shared,
                    &writer,
                    hdr.correlation_id,
                    req,
                    exec_authorized,
                );
            }
            WorkerMessage::FsRequest(req) if is_inbound_peer => {
                fs_proxy::handle_fs_request(
                    &shared,
                    req,
                    fs_authorized,
                    hdr.correlation_id,
                    &writer,
                    stream,
                );
                return Ok(());
            }
            WorkerMessage::SpawnBatch(batch) => {
                if let Err(err) = handle_spawn_batch(&shared, &writer, hdr.correlation_id, batch) {
                    eprintln!("rvisor-worker: journal persistence error during SpawnBatch: {err}");
                    return Err(err);
                }
            }
            WorkerMessage::CancelRequest(req) => {
                if let Err(err) = handle_cancel_request(&shared, &writer, hdr.correlation_id, req) {
                    eprintln!(
                        "rvisor-worker: journal persistence error during CancelRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::TerminateRequest(req) => {
                if is_inbound_peer
                    && !shared.inbound_peer_authorized(
                        peer,
                        peer_addr,
                        &WorkerMessage::TerminateRequest(req),
                    )
                {
                    let resp = WorkerMessage::TerminateResponse(TerminateResponse {
                        job_id: req.job_id,
                        status: TerminateStatus::NotFound,
                    });
                    let _ = writer.send(&resp, hdr.correlation_id);
                    continue;
                }
                if let Err(err) = handle_terminate_request(
                    &shared,
                    &writer,
                    hdr.correlation_id,
                    req,
                    is_inbound_peer,
                ) {
                    eprintln!(
                        "rvisor-worker: journal persistence error during TerminateRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::AuthenticatedTerminateRequest(auth_req) => {
                if is_inbound_peer
                    && !shared.inbound_peer_authorized(
                        peer,
                        peer_addr,
                        &WorkerMessage::AuthenticatedTerminateRequest(auth_req),
                    )
                {
                    let resp = WorkerMessage::TerminateResponse(TerminateResponse {
                        job_id: auth_req.req.job_id,
                        status: TerminateStatus::NotFound,
                    });
                    let _ = writer.send(&resp, hdr.correlation_id);
                    continue;
                }
                if let Err(err) = handle_terminate_request(
                    &shared,
                    &writer,
                    hdr.correlation_id,
                    auth_req.req,
                    is_inbound_peer,
                ) {
                    eprintln!(
                        "rvisor-worker: journal persistence error during AuthenticatedTerminateRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::MaintenanceNoticeRequest(req) => {
                if is_inbound_peer && !maintenance_notice_authorized(&shared, peer) {
                    let resp =
                        WorkerMessage::MaintenanceNoticeResponse(MaintenanceNoticeResponse {
                            job_id: req.job_id,
                            status: MaintenanceNoticeStatus::NotFound,
                        });
                    let _ = writer.send(&resp, hdr.correlation_id);
                    continue;
                }
                handle_maintenance_notice_request(&shared, &writer, hdr.correlation_id, req);
            }
            WorkerMessage::DrainRequest(req) => {
                handle_drain_request(&shared, &writer, hdr.correlation_id, req);
            }
            WorkerMessage::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
                handle_exit_ack(&shared, job_id, attempt, epoch, hdr.correlation_id);
            }
            WorkerMessage::LeaseRenewResponse(resp) => {
                handle_lease_renew_response(&shared, hdr.correlation_id, resp);
            }
            WorkerMessage::ConsoleAttachRequest(_) | WorkerMessage::ConsoleReadRequest(_)
                if !is_inbound_peer => {}
            WorkerMessage::ConsoleAttachRequest(req) => {
                let authorized = shared.inbound_peer_authorized(
                    peer,
                    peer_addr,
                    &WorkerMessage::ConsoleAttachRequest(req),
                );
                handle_console_attach(
                    &shared,
                    hdr.correlation_id,
                    req,
                    authorized,
                    &writer,
                    stream,
                );
                return Ok(());
            }
            WorkerMessage::ConsoleReadRequest(req) => {
                let authorized = shared.inbound_peer_authorized(
                    peer,
                    peer_addr,
                    &WorkerMessage::ConsoleReadRequest(req),
                );
                handle_console_read(&shared, hdr.correlation_id, req, authorized, &writer);
            }
            WorkerMessage::JobSeriesRequest(req) => {
                let authorized = shared.inbound_peer_authorized(
                    peer,
                    peer_addr,
                    &WorkerMessage::JobSeriesRequest(req.clone()),
                );
                handle_job_series_request(&shared, hdr.correlation_id, req, authorized, &writer);
            }
            WorkerMessage::SnapshotRequest(req) if writer.protocol_version() >= 2 => {
                if is_inbound_peer
                    && !shared.inbound_peer_authorized(
                        peer,
                        peer_addr,
                        &WorkerMessage::SnapshotRequest(req),
                    )
                {
                    let resp = WorkerMessage::SnapshotResponse(SnapshotResponse {
                        job_id: req.job_id,
                        epoch: req.epoch,
                        status: SnapshotStatus::NotFound,
                        captured_parts: SnapshotParts::NONE,
                        manifest: BlobId::ZERO,
                        dirty_bytes: 0,
                        message: String::new(),
                        vivid_cpu_tag: None,
                        vivid_machine_view_digest: [0; 32],
                    });
                    let _ = writer.send(&resp, hdr.correlation_id);
                    continue;
                }
                if let Err(err) =
                    handle_snapshot_request(&shared, &writer, hdr.correlation_id, req, peer)
                {
                    eprintln!(
                        "rvisor-worker: journal persistence error during SnapshotRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::AuthenticatedSnapshotRequest(auth_req)
                if writer.protocol_version() >= 2 =>
            {
                if is_inbound_peer
                    && !shared.inbound_peer_authorized(
                        peer,
                        peer_addr,
                        &WorkerMessage::AuthenticatedSnapshotRequest(auth_req),
                    )
                {
                    let resp = WorkerMessage::SnapshotResponse(SnapshotResponse {
                        job_id: auth_req.req.job_id,
                        epoch: auth_req.req.epoch,
                        status: SnapshotStatus::NotFound,
                        captured_parts: SnapshotParts::NONE,
                        manifest: BlobId::ZERO,
                        dirty_bytes: 0,
                        message: String::new(),
                        vivid_cpu_tag: None,
                        vivid_machine_view_digest: [0; 32],
                    });
                    let _ = writer.send(&resp, hdr.correlation_id);
                    continue;
                }
                if let Err(err) = handle_snapshot_request(
                    &shared,
                    &writer,
                    hdr.correlation_id,
                    auth_req.req,
                    peer,
                ) {
                    eprintln!(
                        "rvisor-worker: journal persistence error during AuthenticatedSnapshotRequest: {err}"
                    );
                    return Err(err);
                }
            }
            _ => {
                // Ignore unexpected message directions on an established session.
            }
        }
    }
}

fn handle_job_series_request(
    shared: &WorkerShared,
    correlation_id: u64,
    req: WorkerJobSeriesRequest,
    authorized: bool,
    writer: &FrameWriter,
) {
    let unauthorized = || WorkerJobSeriesResponse {
        job_id: req.job_id,
        attempt: req.attempt,
        status: WorkerJobSeriesStatus::Unauthorized,
        epoch: PlacementEpoch(0),
        interval_ms: 0,
        peaks_sampled: false,
        points: Vec::new(),
    };
    if !authorized {
        let _ = writer.send(
            &WorkerMessage::JobSeriesResponse(unauthorized()),
            correlation_id,
        );
        return;
    }
    let term_ok = {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        req.lease_term == state.lease_term && !state.shutdown
    };
    if !term_ok {
        let _ = writer.send(
            &WorkerMessage::JobSeriesResponse(unauthorized()),
            correlation_id,
        );
        return;
    }
    let resp = match shared.read_job_series(req.job_id, req.attempt, req.t0_unix_ms, req.t1_unix_ms)
    {
        SeriesRead::Points {
            epoch,
            interval_ms,
            peaks_sampled,
            columns,
        } => {
            let mut points = Vec::with_capacity(columns.len());
            for i in 0..columns.len() {
                points.push(WorkerJobSeriesPoint {
                    t_unix_ms: columns.t_unix_ms[i],
                    cpu_usec_total: columns.cpu_usec_total[i],
                    memory_bytes: columns.memory_bytes[i],
                    memory_peak_bytes: columns.memory_peak_bytes[i],
                });
            }
            WorkerJobSeriesResponse {
                job_id: req.job_id,
                attempt: req.attempt,
                status: WorkerJobSeriesStatus::Points,
                epoch,
                interval_ms,
                peaks_sampled,
                points,
            }
        }
        SeriesRead::NeverSampled => WorkerJobSeriesResponse {
            job_id: req.job_id,
            attempt: req.attempt,
            status: WorkerJobSeriesStatus::NeverSampled,
            epoch: PlacementEpoch(0),
            interval_ms: 0,
            peaks_sampled: false,
            points: Vec::new(),
        },
        SeriesRead::Expired => WorkerJobSeriesResponse {
            job_id: req.job_id,
            attempt: req.attempt,
            status: WorkerJobSeriesStatus::Expired,
            epoch: PlacementEpoch(0),
            interval_ms: 0,
            peaks_sampled: false,
            points: Vec::new(),
        },
        SeriesRead::RuntimeHasNoCgroup => WorkerJobSeriesResponse {
            job_id: req.job_id,
            attempt: req.attempt,
            status: WorkerJobSeriesStatus::RuntimeHasNoCgroup,
            epoch: PlacementEpoch(0),
            interval_ms: 0,
            peaks_sampled: false,
            points: Vec::new(),
        },
    };
    let _ = writer.send(&WorkerMessage::JobSeriesResponse(resp), correlation_id);
}
