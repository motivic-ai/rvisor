//! Host capability probing, control-plane transport connection, and one-round-trip `join` handshake.

use std::env;
use std::io::{self, ErrorKind, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_svid::MtlsClientStream;
use rvisor_protocol::{
    GpuTopologySummary, HostProbe, JoinRequest, JoinResponse, PROTOCOL_VERSION, WorkerMessage,
    is_supported_version,
};

use crate::cli::WorkerConfig;
use crate::net::{BoundWorkerNet, WorkerNet};
use crate::probe::{
    ProbeOptions, default_identity, probe_gpu_topology_from_inventory, probe_with_gpus_and_topology,
};
use crate::vivid::Monitor;
use crate::wire::{
    FrameWriter, SharedMtlsReader, SharedMtlsStream, read_worker_frame,
    write_worker_frame_with_version,
};
use crate::worker::gpu_reconcile::{advertised_gpus, host_gpu_inventory};
use crate::worker::inbound::ConnectionReader;
use crate::worker::runtime_io;
use crate::worker::{
    CP_WRITE_TIMEOUT, JoinTrace, connect_tcp_fast, elapsed_us, join_request_frame_version,
};

pub(super) enum ControlPlaneConnect {
    Plain(TcpStream),
    Mtls(Box<MtlsClientStream>),
}

impl ControlPlaneConnect {
    fn set_nodelay(&self, nodelay: bool) {
        match self {
            Self::Plain(s) => {
                let _ = s.set_nodelay(nodelay);
            }
            Self::Mtls(s) => {
                let _ = s.get_ref().set_nodelay(nodelay);
            }
        }
    }

    fn set_io_timeouts(&self, read: Option<Duration>, write: Option<Duration>) {
        match self {
            Self::Plain(s) => {
                let _ = s.set_read_timeout(read);
                let _ = s.set_write_timeout(write);
            }
            Self::Mtls(s) => {
                let _ = s.get_ref().set_read_timeout(read);
                let _ = s.get_ref().set_write_timeout(write);
            }
        }
    }

    fn write_join_request(&mut self, version: u16, msg: &WorkerMessage) -> io::Result<()> {
        match self {
            Self::Plain(s) => write_worker_frame_with_version(s, version, msg, 1),
            Self::Mtls(s) => {
                write_worker_frame_with_version(&mut **s, version, msg, 1)?;
                s.flush()
            }
        }
    }

    fn read_join_response(
        &mut self,
    ) -> io::Result<Option<(rvisor_protocol::FrameHeader, WorkerMessage)>> {
        match self {
            Self::Plain(s) => read_worker_frame(s),
            Self::Mtls(s) => read_worker_frame(&mut **s),
        }
    }

    pub(super) fn split(
        self,
        negotiated_protocol_version: u16,
    ) -> io::Result<(ConnectionReader, Arc<FrameWriter>)> {
        match self {
            Self::Plain(tcp) => {
                let writer = Arc::new(FrameWriter::with_protocol_version(
                    tcp.try_clone()?,
                    negotiated_protocol_version,
                ));
                Ok((ConnectionReader::Plain(tcp), writer))
            }
            Self::Mtls(mtls) => {
                let shared = SharedMtlsStream::new(*mtls)?;
                let writer = Arc::new(FrameWriter::with_mtls_client(
                    Arc::clone(&shared),
                    negotiated_protocol_version,
                ));
                Ok((
                    ConnectionReader::MtlsClient(SharedMtlsReader::new(shared)),
                    writer,
                ))
            }
        }
    }
}

pub(super) struct JoinedControlPlane {
    pub(super) cp_stream: ControlPlaneConnect,
    pub(super) join_resp: JoinResponse,
    pub(super) lease_granted_at: Instant,
    pub(super) probe: HostProbe,
    pub(super) inventory: rvisor_warden_gpu::inventory::HostGpuInventory,
    pub(super) vivid: Option<Monitor>,
    pub(super) bound_net: Option<BoundWorkerNet>,
}

/// Probe host capabilities, bind the optional switch tunnel socket, connect to the
/// control plane, and complete the one-round-trip `join` handshake.
///
/// Returns `Ok(None)` if termination was requested while retrying a reconnect.
#[allow(clippy::too_many_arguments)]
pub(super) fn probe_and_join(
    config: &WorkerConfig,
    warden_bin: &Path,
    bound_addr: SocketAddr,
    bind_us: u64,
    total_start: Instant,
    mtls_runtime: Option<&runtime_io::WorkerMtlsRuntime>,
    term_watcher: &runtime_io::TermSignalWatcher,
    session_idx: u64,
) -> io::Result<Option<JoinedControlPlane>> {
    // 1. Fast host capability probe (off network/DNS).
    let probe_start = Instant::now();
    let root = config
        .gpu_broker_manager
        .as_ref()
        .map_or(Path::new("/"), |m| m.config().sysfs_root.as_path());
    let inventory = host_gpu_inventory(root, &mut io::stderr());
    let (count, classes) = advertised_gpus(&inventory, config.gpu_scrub_command.is_some());
    let gpu_topology = if count > 0 {
        probe_gpu_topology_from_inventory(&inventory)
    } else {
        GpuTopologySummary::default()
    };
    let mut probe = probe_with_gpus_and_topology(
        &ProbeOptions {
            reclaimable: config.reclaimable,
            reclaim_notice_ms: config.reclaim_notice_ms,
            warden_bin: warden_bin.to_path_buf(),
        },
        count,
        classes,
        gpu_topology,
    );
    let tool_dirs: Vec<PathBuf> =
        env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect();
    let vivid = crate::vivid::advertise(config.vivid.clone(), &mut probe, &tool_dirs);
    let identity = config.identity.clone().unwrap_or_else(default_identity);
    let probe_us = elapsed_us(probe_start);

    // 2. Bind the switch tunnel UDP socket (with `--net`) so the tunnel address is
    // known for `JoinRequest`. `--listen` was already bound in `run_with`.
    let bound_net = config.net.as_ref().map(WorkerNet::bind).transpose()?;

    // 3. Connect to `--control-plane` (TCP_NODELAY) and complete one-round-trip join.
    let connect_start = Instant::now();
    let mut cp_stream = match mtls_runtime {
        Some(mtls) => {
            if session_idx == 0 {
                ControlPlaneConnect::Mtls(Box::new(mtls.connect_scheduler(&config.control_plane)?))
            } else {
                let mut backoff = Duration::from_millis(50);
                loop {
                    if term_watcher.is_requested() {
                        return Ok(None);
                    }
                    match mtls.connect_scheduler(&config.control_plane) {
                        Ok(stream) => break ControlPlaneConnect::Mtls(Box::new(stream)),
                        Err(err) => {
                            eprintln!(
                                "rvisor-worker: reconnect to scheduler {} failed: {err}; retrying",
                                config.control_plane
                            );
                            thread::sleep(backoff);
                            backoff = (backoff * 2).min(Duration::from_millis(250));
                        }
                    }
                }
            }
        }
        None => {
            if session_idx == 0 {
                ControlPlaneConnect::Plain(connect_tcp_fast(&config.control_plane)?)
            } else {
                let mut backoff = Duration::from_millis(50);
                loop {
                    if term_watcher.is_requested() {
                        return Ok(None);
                    }
                    match connect_tcp_fast(&config.control_plane) {
                        Ok(stream) => break ControlPlaneConnect::Plain(stream),
                        Err(err) => {
                            eprintln!(
                                "rvisor-worker: reconnect to scheduler {} failed: {err}; retrying",
                                config.control_plane
                            );
                            thread::sleep(backoff);
                            backoff = (backoff * 2).min(Duration::from_millis(250));
                        }
                    }
                }
            }
        }
    };
    cp_stream.set_nodelay(true);
    let connect_us = elapsed_us(connect_start);

    // Anchor lease grant time BEFORE sending JoinRequest so network RTT never
    // shifts the worker fence past the control plane's grant window.
    let join_start = Instant::now();
    let tunnel_addr = bound_net
        .as_ref()
        .map(|net| net.tunnel_addr().to_string())
        .unwrap_or_default();
    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity,
        listen_addr: bound_addr.to_string(),
        tunnel_addr,
        probe: probe.clone(),
    });
    // Frame `JoinRequest` at `PROTOCOL_VERSION`; every join carries `tunnel_addr`
    // and `gpu_classes`.
    if session_idx > 0 {
        cp_stream.set_io_timeouts(Some(CP_WRITE_TIMEOUT), Some(CP_WRITE_TIMEOUT));
    }
    let join_frame_version = join_request_frame_version(&probe);
    cp_stream.write_join_request(join_frame_version, &join_req)?;

    let join_resp = match cp_stream.read_join_response()? {
        Some((_, WorkerMessage::JoinResponse(resp))) => resp,
        Some((_, other)) => {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("expected JoinResponse on join, got {other:?}"),
            ));
        }
        None => {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "control plane closed connection before JoinResponse",
            ));
        }
    };
    if session_idx > 0 {
        cp_stream.set_io_timeouts(None, Some(CP_WRITE_TIMEOUT));
    }
    if !is_supported_version(join_resp.negotiated_protocol_version) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "control plane negotiated unsupported protocol version {}",
                join_resp.negotiated_protocol_version
            ),
        ));
    }
    let negotiated_protocol_version = join_resp.negotiated_protocol_version;
    let lease_granted_at = join_start;
    let join_rtt_us = elapsed_us(join_start);
    let total_us = elapsed_us(total_start);

    let trace = JoinTrace {
        probe_us,
        bind_us,
        connect_us,
        join_rtt_us,
        total_us,
    };
    eprintln!(
        "join_trace worker_id={} lease_term={} proto={} probe_us={} bind_us={} connect_us={} join_rtt_us={} total_us={}",
        join_resp.worker_id,
        join_resp.lease_term.0,
        negotiated_protocol_version,
        trace.probe_us,
        trace.bind_us,
        trace.connect_us,
        trace.join_rtt_us,
        trace.total_us,
    );

    Ok(Some(JoinedControlPlane {
        cp_stream,
        join_resp,
        lease_granted_at,
        probe,
        inventory,
        vivid,
        bound_net,
    }))
}
