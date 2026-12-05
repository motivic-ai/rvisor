#![forbid(unsafe_code)]

//! Runtime mTLS 1.3 SVID management, `SIGTERM`/`SIGINT` graceful shutdown watcher,
//! `--upgrade-handover-sock` Unix listener, and deadlock-free mTLS console relay
//! for `rvisor-worker`.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_svid::service::ServicePemBootstrap;
use rvisor_infra_svid::{
    MtlsClientStream, MtlsServerStream, PemReloadOutcome, PemReloadTrigger, PemSvidReloader,
    RotatingSvidStore, SvidPemPaths, SvidRole, SvidRoleKind, TrustBundleStore,
};

use crate::cli::WorkerTlsConfig;
use crate::console::{Console, ConsoleHub};
use crate::mtls::{WorkerMtlsConfig, WorkerMtlsConnector, WorkerMtlsListener};
use crate::wire::{FrameWriter, SharedMtlsReader, SharedMtlsStream};
use crate::worker::{WorkerShared, signal_shutdown};

/// Periodic change-aware PEM SVID reload interval alongside `SIGHUP` reloads.
#[cfg(unix)]
const PERIODIC_SVID_RELOAD_INTERVAL: Duration = Duration::from_secs(60);

/// Allowed SPIFFE peer roles on the worker's inbound `--listen` mTLS listener.
const WORKER_LISTEN_ALLOWED_ROLES: [SvidRoleKind; 3] = [
    SvidRoleKind::Api,
    SvidRoleKind::Scheduler,
    SvidRoleKind::Edge,
];

/// Validate that a leaf SVID carries `SvidRole::Worker` in `expected_region`.
fn validate_worker_leaf_identity(
    svid_id: &rvisor_infra_svid::SvidId,
    expected_region: &str,
) -> Result<(), String> {
    match svid_id.role() {
        Ok(SvidRole::Worker { region, .. }) => {
            if region != expected_region {
                return Err(format!(
                    "loaded leaf SVID {svid_id} has region {region:?}, expected {expected_region:?}"
                ));
            }
            Ok(())
        }
        Ok(other) => Err(format!(
            "loaded leaf SVID {svid_id} has role {:?}, expected {:?}",
            other.kind(),
            SvidRoleKind::Worker
        )),
        Err(err) => Err(format!(
            "loaded leaf SVID {svid_id} has invalid SPIFFE role: {err}"
        )),
    }
}

/// Shared mTLS 1.3 runtime for a running `rvisor-worker` instance.
///
/// Shares one [`PemSvidReloader`] (and its [`rvisor_infra_svid::RotatingSvidStore`]
/// and [`rvisor_infra_svid::TrustBundleStore`]) across both outbound
/// [`WorkerMtlsConnector`] (`--control-plane`) and inbound [`WorkerMtlsListener`]
/// (`--listen`).
pub(crate) struct WorkerMtlsRuntime {
    trust_domain: String,
    connector: WorkerMtlsConnector,
    listener: Arc<WorkerMtlsListener>,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    reloader: PemSvidReloader,
    #[cfg(unix)]
    _reload_handle: rvisor_infra_svid::PemSvidReloadHandle,
}

impl WorkerMtlsRuntime {
    /// Load and validate on-disk PEM SVID files (fail closed), build the shared
    /// [`WorkerMtlsConnector`] and [`WorkerMtlsListener`], and spawn the Unix
    /// `SIGHUP` + 60s periodic [`PemSvidReloader`].
    pub(crate) fn init(tls: &WorkerTlsConfig, listen_tcp: TcpListener) -> io::Result<Self> {
        let paths = SvidPemPaths::new(
            &tls.cert_path,
            &tls.key_path,
            &tls.trust_bundle_path,
            &tls.trust_domain,
        );
        let loaded = ServicePemBootstrap::load_from_paths(paths, &tls.trust_domain, &tls.region)
            .map_err(|e| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("failed to load worker mTLS SVID PEM files: {e}"),
                )
            })?;
        validate_worker_leaf_identity(&loaded.local_svid, &tls.region)
            .map_err(|msg| io::Error::new(ErrorKind::InvalidInput, msg))?;

        let expected_region = tls.region.clone();
        let reloader = loaded
            .reloader()
            .with_expected_role(SvidRoleKind::Worker)
            .with_validator(move |leaf, _bundle| {
                validate_worker_leaf_identity(&leaf.svid_id, &expected_region)
            });

        let resolver = Arc::clone(&loaded.resolver);
        let trust_bundle = loaded.trust_bundle.clone();

        let connector = WorkerMtlsConnector::new(
            &tls.trust_domain,
            &tls.region,
            Arc::clone(&resolver),
            trust_bundle.clone(),
        )
        .map_err(|e| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("failed to build worker mTLS connector: {e}"),
            )
        })?;

        let listener_cfg = WorkerMtlsConfig::new(
            &tls.trust_domain,
            &tls.region,
            Arc::clone(&resolver),
            trust_bundle.clone(),
        )
        .with_allowed_roles(WORKER_LISTEN_ALLOWED_ROLES);
        let listener = Arc::new(
            WorkerMtlsListener::from_listener(listen_tcp, listener_cfg).map_err(|e| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("failed to build worker mTLS listener: {e}"),
                )
            })?,
        );

        #[cfg(unix)]
        let reload_handle = rvisor_infra_svid::spawn_pem_reloader(
            reloader.clone(),
            Some(PERIODIC_SVID_RELOAD_INTERVAL),
            |trigger, res| match res {
                Ok(PemReloadOutcome::Swapped(svid_id)) => {
                    let kind = match trigger {
                        PemReloadTrigger::Sighup => "SIGHUP",
                        PemReloadTrigger::Interval => "periodic",
                    };
                    eprintln!("rvisor-worker: {kind} reloaded SVID {svid_id}");
                }
                Ok(PemReloadOutcome::Unchanged) => {}
                Err(err) => {
                    let kind = match trigger {
                        PemReloadTrigger::Sighup => "SIGHUP",
                        PemReloadTrigger::Interval => "periodic",
                    };
                    eprintln!("rvisor-worker: {kind} SVID reload failed: {err}");
                }
            },
        )
        .map_err(|e| io::Error::other(format!("failed to register SIGHUP SVID reloader: {e}")))?;

        Ok(Self {
            trust_domain: tls.trust_domain.clone(),
            connector,
            listener,
            resolver,
            trust_bundle,
            reloader,
            #[cfg(unix)]
            _reload_handle: reload_handle,
        })
    }

    pub(crate) fn listener(&self) -> &Arc<WorkerMtlsListener> {
        &self.listener
    }

    pub(crate) fn resolver(&self) -> &Arc<RotatingSvidStore> {
        &self.resolver
    }

    pub(crate) fn trust_bundle(&self) -> &TrustBundleStore {
        &self.trust_bundle
    }

    pub(crate) fn reloader(&self) -> &PemSvidReloader {
        &self.reloader
    }

    /// Dial `--control-plane` over mTLS 1.3, verifying the server presents a
    /// `Scheduler` SVID in our configured trust domain and region.
    pub(crate) fn connect_scheduler(&self, addr: &str) -> io::Result<MtlsClientStream> {
        let sock_addr = resolve_socket_addr_fast(addr)?;
        let (stream, _peer_svid) = self
            .connector
            .connect_scheduler(sock_addr, &self.trust_domain)
            .map_err(|e| {
                io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!("mTLS connect to scheduler {addr} failed: {e}"),
                )
            })?;
        Ok(stream)
    }
}

fn resolve_socket_addr_fast(addr: &str) -> io::Result<SocketAddr> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        return Ok(sock);
    }
    addr.to_socket_addrs()?.next().ok_or_else(|| {
        io::Error::new(
            ErrorKind::AddrNotAvailable,
            format!("control-plane address `{addr}` resolved to no addresses"),
        )
    })
}

type ActiveSessionSlot = Arc<Mutex<Option<(Arc<WorkerShared>, Arc<FrameWriter>)>>>;

/// RAII `SIGTERM`/`SIGINT` watcher that triggers immediate graceful worker shutdown.
pub(crate) struct TermSignalWatcher {
    requested: Arc<AtomicBool>,
    active_session: ActiveSessionSlot,
    #[cfg(unix)]
    watcher_stop: Arc<AtomicBool>,
    #[cfg(unix)]
    sig_ids: Vec<signal_hook::SigId>,
    #[cfg(unix)]
    wake_tx: Option<UnixStream>,
    #[cfg(unix)]
    thread: Option<JoinHandle<()>>,
}

impl TermSignalWatcher {
    pub(crate) fn install() -> io::Result<Self> {
        let requested = Arc::new(AtomicBool::new(false));
        let active_session: ActiveSessionSlot = Arc::new(Mutex::new(None));

        #[cfg(unix)]
        {
            let watcher_stop = Arc::new(AtomicBool::new(false));
            let (mut wake_rx, wake_tx) = UnixStream::pair()?;
            let mut sig_ids = Vec::with_capacity(2);
            for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
                let tx_clone = wake_tx.try_clone()?;
                let id = signal_hook::low_level::pipe::register(sig, tx_clone)?;
                sig_ids.push(id);
            }

            let req_clone = Arc::clone(&requested);
            let sess_clone = Arc::clone(&active_session);
            let stop_clone = Arc::clone(&watcher_stop);
            let thread = thread::Builder::new()
                .name("worker-term-sig".into())
                .spawn(move || {
                    let mut buf = [0u8; 16];
                    loop {
                        match wake_rx.read(&mut buf) {
                            Ok(0) => break,
                            Ok(_) => {
                                if stop_clone.load(Ordering::Acquire) {
                                    break;
                                }
                                req_clone.store(true, Ordering::Release);
                                let session =
                                    sess_clone.lock().unwrap_or_else(|e| e.into_inner()).clone();
                                if let Some((shared, cp_writer)) = session {
                                    signal_shutdown(&shared, &cp_writer, None);
                                }
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(_) => break,
                        }
                    }
                })?;

            Ok(Self {
                requested,
                active_session,
                watcher_stop,
                sig_ids,
                wake_tx: Some(wake_tx),
                thread: Some(thread),
            })
        }

        #[cfg(not(unix))]
        Ok(Self {
            requested,
            active_session,
        })
    }

    pub(crate) fn is_requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    pub(crate) fn register_session(&self, shared: Arc<WorkerShared>, cp_writer: Arc<FrameWriter>) {
        *self
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some((Arc::clone(&shared), Arc::clone(&cp_writer)));
        if self.is_requested() {
            signal_shutdown(&shared, &cp_writer, None);
        }
    }

    pub(crate) fn clear_session(&self) {
        *self
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Drop for TermSignalWatcher {
    fn drop(&mut self) {
        self.clear_session();
        #[cfg(unix)]
        {
            self.watcher_stop.store(true, Ordering::Release);
            for id in self.sig_ids.drain(..) {
                signal_hook::low_level::unregister(id);
            }
            if let Some(mut tx) = self.wake_tx.take() {
                let _ = tx.write(&[0u8]);
                drop(tx);
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

/// Bound `--upgrade-handover-sock` Unix listener with `0600` permissions and
/// automatic cleanup on drop.
#[cfg(unix)]
pub(crate) struct UpgradeHandoverEndpoint {
    path: PathBuf,
    listener: UnixListener,
}

#[cfg(unix)]
impl UpgradeHandoverEndpoint {
    pub(crate) fn bind(path: PathBuf) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        if path.as_os_str().is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "--upgrade-handover-sock path must not be empty",
            ));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.is_dir()
        {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                format!(
                    "--upgrade-handover-sock parent directory does not exist: {}",
                    parent.display()
                ),
            ));
        }

        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!(
                        "--upgrade-handover-sock `{}` already exists and is not a Unix domain socket",
                        path.display()
                    ),
                ));
            }
            match UnixStream::connect(&path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        ErrorKind::AddrInUse,
                        format!(
                            "--upgrade-handover-sock `{}` is already bound by a live process",
                            path.display()
                        ),
                    ));
                }
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(&path)?;
                }
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!(
                            "--upgrade-handover-sock `{}` exists and is not a stale socket: {e}",
                            path.display()
                        ),
                    ));
                }
            }
        }

        let listener = UnixListener::bind(&path)?;
        if let Err(err) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
        if let Err(err) = listener.set_nonblocking(true) {
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
        Ok(Self { path, listener })
    }

    pub(crate) fn try_clone_listener(&self) -> io::Result<UnixListener> {
        self.listener.try_clone()
    }

    #[allow(dead_code)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
impl Drop for UpgradeHandoverEndpoint {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Accept loop for `--upgrade-handover-sock` exposing live worker handover state
/// (`HandoverEnvelope` + `SCM_RIGHTS` `--listen` FD + `HandoverAck`) to a same-UID
/// standby worker process.
#[cfg(unix)]
pub(crate) fn run_upgrade_handover_loop(
    listener: UnixListener,
    listen_tcp: TcpListener,
    shared: Arc<WorkerShared>,
) {
    use crate::live_upgrade::WorkerUpgradeCoordinator;

    const POLL_INTERVAL: Duration = Duration::from_millis(50);
    let mut coordinator = WorkerUpgradeCoordinator::new();

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((conn, _addr)) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                let _ = conn.set_nonblocking(false);
                handle_upgrade_handover_connection(&conn, &listen_tcp, &shared, &mut coordinator);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = shared
                    .shutdown_cv
                    .wait_timeout(guard, POLL_INTERVAL)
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
                    .wait_timeout(guard, POLL_INTERVAL)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn handle_upgrade_handover_connection(
    conn: &UnixStream,
    listen_tcp: &TcpListener,
    shared: &WorkerShared,
    coordinator: &mut crate::live_upgrade::WorkerUpgradeCoordinator,
) {
    use std::os::fd::AsFd;

    use crate::live_upgrade::{HandoverAck, WorkerUpgradeState};

    let Ok(peer) = rustix::net::sockopt::socket_peercred(conn) else {
        return;
    };
    let expected_uid = rustix::process::geteuid();
    if peer.uid != expected_uid {
        eprintln!(
            "rvisor-worker: rejecting upgrade handover peer uid {} (expected {})",
            peer.uid.as_raw(),
            expected_uid.as_raw()
        );
        return;
    }

    if coordinator.state() != WorkerUpgradeState::Active {
        return;
    }
    if coordinator.begin_upgrade().is_err() {
        return;
    }

    let envelope = shared.build_handover_envelope();
    let fds = [listen_tcp.as_fd()];
    match coordinator.execute_handover_with_net(
        conn,
        &envelope,
        &fds,
        &[],
        shared.net.as_ref(),
        Duration::from_secs(5),
    ) {
        Ok(outcome) => {
            if let HandoverAck::Accepted {
                standby_pid,
                standby_version,
            } = outcome.ack
            {
                if let Some(gpu_broker) = shared.gpu_broker.as_deref()
                    && let Err(err) =
                        coordinator.release_gpu_brokers_after_handoff(&envelope, gpu_broker)
                {
                    eprintln!(
                        "rvisor-worker: live upgrade GPU broker ownership release failed: {err}"
                    );
                }
                eprintln!(
                    "rvisor-worker: live upgrade handover accepted by standby pid={standby_pid} version={standby_version}"
                );
            }
        }
        Err(err) => {
            eprintln!("rvisor-worker: live upgrade handover rolled back: {err}");
        }
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn handle_upgrade_handover_connection(
    _conn: &UnixStream,
    _listen_tcp: &TcpListener,
    _shared: &WorkerShared,
    _coordinator: &mut crate::live_upgrade::WorkerUpgradeCoordinator,
) {
}

/// Relay a console attach session bidirectionally over an authenticated mTLS 1.3
/// stream without blocking [`ConsoleHub`]'s `mio` event loop or deadlocking the
/// TLS mutex.
pub(crate) fn relay_console_over_mtls(
    hub: &Arc<ConsoleHub>,
    console: &Arc<Console>,
    offset: u64,
    mtls_reader: SharedMtlsReader<MtlsServerStream>,
) {
    let Ok(bridge_listener) = TcpListener::bind("127.0.0.1:0") else {
        hub.release(console);
        return;
    };
    let Ok(bridge_addr) = bridge_listener.local_addr() else {
        hub.release(console);
        return;
    };
    let Ok(mut tls_side_write) = TcpStream::connect(bridge_addr) else {
        hub.release(console);
        return;
    };
    let Ok(expected_peer) = tls_side_write.local_addr() else {
        hub.release(console);
        return;
    };
    let console_side = loop {
        let Ok((stream, peer)) = bridge_listener.accept() else {
            hub.release(console);
            return;
        };
        if peer == expected_peer {
            break stream;
        }
    };
    let _ = tls_side_write.set_nodelay(true);
    let Ok(mut tls_side_read) = tls_side_write.try_clone() else {
        hub.release(console);
        return;
    };

    // Clear the inbound framing read timeout so idle console stdin does not
    // disconnect a live streaming console session after 5 seconds.
    let _ = mtls_reader.shared().raw_tcp().set_read_timeout(None);

    let shared_mtls: Arc<SharedMtlsStream<MtlsServerStream>> = Arc::clone(mtls_reader.shared());
    let tx_mtls = Arc::clone(&shared_mtls);
    let tx_handle = match thread::Builder::new()
        .name("console-mtls-tx".into())
        .spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match tls_side_read.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx_mtls.write_all_flushed(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            tx_mtls.shutdown();
        }) {
        Ok(h) => h,
        Err(_) => {
            let _ = tls_side_write.shutdown(Shutdown::Both);
            shared_mtls.shutdown();
            hub.release(console);
            return;
        }
    };

    hub.attach(console, console_side, offset);

    let mut rx_reader = mtls_reader;
    let mut buf = [0u8; 16 * 1024];
    loop {
        match rx_reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tls_side_write.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = tls_side_write.shutdown(Shutdown::Both);
    shared_mtls.shutdown();
    let _ = tx_handle.join();
}
