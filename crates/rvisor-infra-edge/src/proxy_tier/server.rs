use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use crate::sni_proxy::{
    DEFAULT_HELLO_READ_TIMEOUT, DEFAULT_MAX_CLIENT_HELLO_BYTES, DrainReport, ProxyV2Header,
    read_client_hello_sni,
};

use super::domains::{
    IngressDirectory, TLS_ALERT_FATAL_INTERNAL_ERROR, TLS_ALERT_FATAL_UNRECOGNIZED_NAME,
};
use super::pool::RequestContext;
use super::scale_from_zero::{ScaleFromZeroCoordinator, ScaleFromZeroError};

const DEFAULT_MAX_CONNECTIONS: usize = 1024;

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

// ===========================================================================
// 4. Production Shared-Address Port-443 Proxy Tier Server (with Replica & Node Drain)
// ===========================================================================

/// Configuration for [`ProxyTierServer`].
#[derive(Clone, Debug)]
pub struct ProxyTierConfig {
    pub listen_addr: SocketAddr,
    pub max_client_hello_bytes: usize,
    pub hello_read_timeout: Duration,
    pub backend_connect_timeout: Duration,
    /// When `true`, prepend `PP2_TYPE_AUTHORITY` TLV containing the SNI hostname to PROXY v2.
    pub include_authority_tlv: bool,
}

impl Default for ProxyTierConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            max_client_hello_bytes: DEFAULT_MAX_CLIENT_HELLO_BYTES,
            hello_read_timeout: DEFAULT_HELLO_READ_TIMEOUT,
            backend_connect_timeout: Duration::from_secs(3),
            include_authority_tlv: true,
        }
    }
}

/// Result returned by [`ProxyTierServer::begin_replica_drain`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicaDrainReport {
    pub service_id: String,
    pub replica_id: JobId,
    pub drained_gracefully: usize,
    pub forcibly_reset: usize,
    pub elapsed: Duration,
}

/// Metrics tracked by [`ProxyTierServer`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProxyTierMetrics {
    pub connections_accepted: u64,
    pub connections_routed: u64,
    pub connections_sni_failed: u64,
    pub connections_rejected_unverified_or_unknown: u64,
    pub connections_scale_from_zero_held: u64,
    pub connections_scale_from_zero_timeout: u64,
    pub connections_scale_from_zero_cap_rejected: u64,
    pub connections_backend_failed: u64,
    pub replica_drain_resets: u64,
    pub node_drain_resets: u64,
}

struct TrackedConn {
    service_id: Option<String>,
    replica_id: Option<JobId>,
    client: TcpStream,
    backend: Option<TcpStream>,
}

struct TierSharedState {
    draining_node: AtomicBool,
    force_reset_all: AtomicBool,
    next_conn_id: AtomicU64,
    active: Mutex<HashMap<u64, TrackedConn>>,
    active_cv: Condvar,
    metrics: Mutex<ProxyTierMetrics>,
}

/// Production shared-address port-443 SNI pass-through proxy tier supporting:
/// - Domain directory lookup (single-label wildcard + fail-closed custom domains)
/// - Replica-pool balancing (`RoundRobin`, `LeastInFlight`, `BoundedConsistentHash`, `LeastLoadedReported`)
/// - Scale-from-zero first-bytes ClientHello hold & replay
/// - Independent departing-replica drain AND departing-proxy-node drain
/// - Compliant PROXY protocol v2 + authority TLV carrying exact external client IP
pub struct ProxyTierServer {
    listen_addr: SocketAddr,
    directory: Arc<dyn IngressDirectory>,
    scale_from_zero: Arc<ScaleFromZeroCoordinator>,
    shared: Arc<TierSharedState>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ProxyTierServer {
    pub fn start(
        config: ProxyTierConfig,
        directory: Arc<dyn IngressDirectory>,
        scale_from_zero: Arc<ScaleFromZeroCoordinator>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen_addr)?;
        let listen_addr = listener.local_addr()?;

        let shared = Arc::new(TierSharedState {
            draining_node: AtomicBool::new(false),
            force_reset_all: AtomicBool::new(false),
            next_conn_id: AtomicU64::new(1),
            active: Mutex::new(HashMap::new()),
            active_cv: Condvar::new(),
            metrics: Mutex::new(ProxyTierMetrics::default()),
        });

        let shared_bg = Arc::clone(&shared);
        let dir_bg = Arc::clone(&directory);
        let s0_bg = Arc::clone(&scale_from_zero);
        let active_permits = Arc::new(AtomicUsize::new(0));
        let permits_bg = Arc::clone(&active_permits);

        let accept_thread = thread::Builder::new()
            .name("rvisor-proxy-tier-accept".into())
            .spawn(move || {
                loop {
                    if shared_bg.draining_node.load(Ordering::Acquire) {
                        break;
                    }
                    match listener.accept() {
                        Ok((stream, client_addr)) => {
                            if shared_bg.draining_node.load(Ordering::Acquire) {
                                let _ = stream.shutdown(Shutdown::Both);
                                break;
                            }
                            let Some(permit) =
                                ConnectionPermit::try_acquire(&permits_bg, DEFAULT_MAX_CONNECTIONS)
                            else {
                                let _ = stream.shutdown(Shutdown::Both);
                                continue;
                            };
                            let conn_id = shared_bg.next_conn_id.fetch_add(1, Ordering::Relaxed);
                            shared_bg.metrics.lock().unwrap().connections_accepted += 1;
                            if let Ok(client_clone) = stream.try_clone() {
                                shared_bg.active.lock().unwrap().insert(
                                    conn_id,
                                    TrackedConn {
                                        service_id: None,
                                        replica_id: None,
                                        client: client_clone,
                                        backend: None,
                                    },
                                );
                            }
                            let cfg = config.clone();
                            let d = Arc::clone(&dir_bg);
                            let s0 = Arc::clone(&s0_bg);
                            let st = Arc::clone(&shared_bg);
                            let _ = thread::Builder::new()
                                .name(format!("rvisor-proxy-tier-{conn_id}"))
                                .spawn(move || {
                                    let _permit = permit;
                                    handle_tier_connection(
                                        conn_id,
                                        stream,
                                        client_addr,
                                        listen_addr,
                                        cfg,
                                        d,
                                        s0,
                                        st,
                                    );
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            if shared_bg.draining_node.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
                drop(listener);
            })?;

        Ok(Self {
            listen_addr,
            directory,
            scale_from_zero,
            shared,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn metrics(&self) -> ProxyTierMetrics {
        self.shared.metrics.lock().unwrap().clone()
    }

    pub fn active_connections(&self) -> usize {
        self.shared.active.lock().unwrap().len()
    }

    /// Notify scale-from-zero waiters that a replica for `service_id` is now ready.
    pub fn notify_replica_ready(&self, service_id: &str) {
        self.scale_from_zero.notify_replica_ready(service_id);
    }

    /// Gracefully drain one departing replica of `service_id`:
    /// 1. Marks replica `Draining` immediately so zero new connections choose it.
    /// 2. Keeps existing long-lived connections pinned to that replica alive up to `timeout`.
    /// 3. At `timeout`, forcibly shuts down only remaining connections on that departing replica
    ///    (never disturbing connections on healthy replicas) and removes the replica from the pool.
    pub fn begin_replica_drain(
        &self,
        service_id: &str,
        replica_id: JobId,
        timeout: Duration,
    ) -> ReplicaDrainReport {
        let start = Instant::now();
        let deadline = start + timeout;

        if let Some(pool) = self.directory.get_service_pool(service_id) {
            pool.mark_replica_draining(replica_id, deadline);
        }

        let count_matching = |map: &HashMap<u64, TrackedConn>| -> usize {
            map.values()
                .filter(|c| {
                    c.service_id.as_deref() == Some(service_id) && c.replica_id == Some(replica_id)
                })
                .count()
        };

        let mut active = self.shared.active.lock().unwrap();
        let initial = count_matching(&active);

        while count_matching(&active) > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (next, _) = self
                .shared
                .active_cv
                .wait_timeout(active, wait_for)
                .unwrap();
            active = next;
        }

        let remaining = count_matching(&active);
        let drained_gracefully = initial.saturating_sub(remaining);

        if remaining > 0 {
            for conn in active.values() {
                if conn.service_id.as_deref() == Some(service_id)
                    && conn.replica_id == Some(replica_id)
                {
                    let _ = conn.client.shutdown(Shutdown::Both);
                    if let Some(ref b) = conn.backend {
                        let _ = b.shutdown(Shutdown::Both);
                    }
                }
            }
            self.shared.metrics.lock().unwrap().replica_drain_resets += remaining as u64;
            let cleanup_deadline = Instant::now() + Duration::from_secs(2);
            while count_matching(&active) > 0 && Instant::now() < cleanup_deadline {
                let wait_for = cleanup_deadline.saturating_duration_since(Instant::now());
                let (next, _) = self
                    .shared
                    .active_cv
                    .wait_timeout(active, wait_for)
                    .unwrap();
                active = next;
            }
        }
        drop(active);

        if let Some(pool) = self.directory.get_service_pool(service_id) {
            pool.remove_replica(replica_id);
        }

        ReplicaDrainReport {
            service_id: service_id.to_owned(),
            replica_id,
            drained_gracefully,
            forcibly_reset: remaining,
            elapsed: start.elapsed(),
        }
    }

    /// Begin a bounded graceful drain of this entire proxy node.
    pub fn begin_node_drain(&mut self, timeout: Duration) -> DrainReport {
        let start = Instant::now();
        self.shared.draining_node.store(true, Ordering::Release);

        if self.accept_thread.is_some() {
            let wake_addr = match self.listen_addr {
                SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port())
                }
                SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                    SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), v6.port())
                }
                other => other,
            };
            let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(200));
        }

        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }

        let deadline = start + timeout;
        let mut active = self.shared.active.lock().unwrap();
        let initial = active.len();

        while !active.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (next, _) = self
                .shared
                .active_cv
                .wait_timeout(active, wait_for)
                .unwrap();
            active = next;
        }

        let forcibly_reset = active.len();
        let drained_gracefully = initial.saturating_sub(forcibly_reset);
        if forcibly_reset > 0 {
            self.shared.force_reset_all.store(true, Ordering::Release);
            for conn in active.values() {
                let _ = conn.client.shutdown(Shutdown::Both);
                if let Some(ref b) = conn.backend {
                    let _ = b.shutdown(Shutdown::Both);
                }
            }
            self.shared.metrics.lock().unwrap().node_drain_resets += forcibly_reset as u64;
            let cleanup_deadline = Instant::now() + Duration::from_secs(2);
            while !active.is_empty() && Instant::now() < cleanup_deadline {
                let wait_for = cleanup_deadline.saturating_duration_since(Instant::now());
                let (next, _) = self
                    .shared
                    .active_cv
                    .wait_timeout(active, wait_for)
                    .unwrap();
                active = next;
            }
        }
        drop(active);

        DrainReport {
            drained_gracefully,
            forcibly_reset,
            elapsed: start.elapsed(),
        }
    }
}

impl Drop for ProxyTierServer {
    fn drop(&mut self) {
        if self.accept_thread.is_some() || !self.shared.active.lock().unwrap().is_empty() {
            let _ = self.begin_node_drain(Duration::from_millis(200));
        }
    }
}

struct TierConnGuard {
    conn_id: u64,
    shared: Arc<TierSharedState>,
}

impl Drop for TierConnGuard {
    fn drop(&mut self) {
        self.shared.active.lock().unwrap().remove(&self.conn_id);
        self.shared.active_cv.notify_all();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_tier_connection(
    conn_id: u64,
    mut client: TcpStream,
    client_addr: SocketAddr,
    local_addr: SocketAddr,
    config: ProxyTierConfig,
    directory: Arc<dyn IngressDirectory>,
    scale_from_zero: Arc<ScaleFromZeroCoordinator>,
    shared: Arc<TierSharedState>,
) {
    let _guard = TierConnGuard {
        conn_id,
        shared: Arc::clone(&shared),
    };
    let _ = client.set_nodelay(true);

    // 1. Streaming bounded TLS ClientHello SNI extraction.
    let (sni, raw_hello) = match read_client_hello_sni(
        &mut client,
        config.max_client_hello_bytes,
        config.hello_read_timeout,
    ) {
        Ok(res) => res,
        Err(_) => {
            shared.metrics.lock().unwrap().connections_sni_failed += 1;
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
    };

    // 2. Fail-closed directory lookup (rejects platform API/console, unverified/revoked custom domains).
    let resolved = match directory.resolve_hostname(&sni) {
        Ok(r) => r,
        Err(_) => {
            shared
                .metrics
                .lock()
                .unwrap()
                .connections_rejected_unverified_or_unknown += 1;
            let _ = client.write_all(&TLS_ALERT_FATAL_UNRECOGNIZED_NAME);
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
    };

    // 3. Acquire an eligible replica via the service's BalancingPolicy, holding ClientHello
    //    bytes up to `cold_start_timeout` if scale-from-zero is active.
    let ctx = RequestContext::from_client_addr(client_addr);
    let was_zero = resolved.pool.eligible_replica_count() == 0 && resolved.pool.scale_from_zero();
    if was_zero {
        shared
            .metrics
            .lock()
            .unwrap()
            .connections_scale_from_zero_held += 1;
    }

    let lease = match scale_from_zero.acquire_or_hold(&resolved.pool, raw_hello.len(), &ctx) {
        Ok(l) => l,
        Err(ScaleFromZeroError::HoldLimitExceeded) => {
            shared
                .metrics
                .lock()
                .unwrap()
                .connections_scale_from_zero_cap_rejected += 1;
            let _ = client.write_all(&TLS_ALERT_FATAL_INTERNAL_ERROR);
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
        Err(ScaleFromZeroError::ColdStartTimeout) => {
            shared
                .metrics
                .lock()
                .unwrap()
                .connections_scale_from_zero_timeout += 1;
            let _ = client.write_all(&TLS_ALERT_FATAL_INTERNAL_ERROR);
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
        Err(_) => {
            shared.metrics.lock().unwrap().connections_backend_failed += 1;
            let _ = client.write_all(&TLS_ALERT_FATAL_INTERNAL_ERROR);
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
    };

    // 4. Connect to chosen replica and tag active registry entry with `(service_id, replica_id)`.
    let mut backend =
        match TcpStream::connect_timeout(&lease.addr(), config.backend_connect_timeout) {
            Ok(s) => s,
            Err(_) => {
                shared.metrics.lock().unwrap().connections_backend_failed += 1;
                let _ = client.write_all(&TLS_ALERT_FATAL_INTERNAL_ERROR);
                let _ = client.shutdown(Shutdown::Both);
                return;
            }
        };
    let _ = backend.set_nodelay(true);

    if let Ok(backend_clone) = backend.try_clone() {
        let mut active = shared.active.lock().unwrap();
        if let Some(entry) = active.get_mut(&conn_id) {
            entry.service_id = Some(resolved.service_id.clone());
            entry.replica_id = Some(lease.replica_id());
            entry.backend = Some(backend_clone);
        }
    }
    if shared.force_reset_all.load(Ordering::Acquire) {
        let _ = client.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
        return;
    }
    let _ = client.set_read_timeout(None);

    // 5. Write compliant PROXY protocol v2 binary preamble carrying exact client IP + optional SNI TLV,
    //    then replay the exact buffered ClientHello bytes verbatim.
    let mut proxy_hdr = match ProxyV2Header::proxy(client_addr, local_addr) {
        Ok(h) => h,
        Err(_) => {
            let _ = client.shutdown(Shutdown::Both);
            let _ = backend.shutdown(Shutdown::Both);
            return;
        }
    };
    if config.include_authority_tlv {
        proxy_hdr = proxy_hdr.with_authority(&sni);
    }
    let encoded_hdr = proxy_hdr.encode();
    if backend.write_all(&encoded_hdr).is_err() || backend.write_all(&raw_hello).is_err() {
        shared.metrics.lock().unwrap().connections_backend_failed += 1;
        let _ = client.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
        return;
    }
    shared.metrics.lock().unwrap().connections_routed += 1;

    // 6. Full-duplex verbatim encrypted splice (in-flight lease held until connection closes!).
    splice_streams(client, backend);
    drop(lease);
}

pub(super) fn splice_streams(mut client: TcpStream, mut backend: TcpStream) {
    let Ok(mut client_r) = client.try_clone() else {
        return;
    };
    let Ok(mut backend_w) = backend.try_clone() else {
        return;
    };

    let c2b = thread::spawn(move || {
        let mut buf = [0u8; 16_384];
        loop {
            match client_r.read(&mut buf) {
                Ok(0) => {
                    let _ = backend_w.shutdown(Shutdown::Write);
                    break;
                }
                Ok(n) => {
                    if backend_w.write_all(&buf[..n]).is_err() {
                        let _ = client_r.shutdown(Shutdown::Both);
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = backend_w.shutdown(Shutdown::Both);
                    break;
                }
            }
        }
    });

    let mut buf = [0u8; 16_384];
    loop {
        match backend.read(&mut buf) {
            Ok(0) => {
                let _ = client.shutdown(Shutdown::Write);
                break;
            }
            Ok(n) => {
                if client.write_all(&buf[..n]).is_err() {
                    let _ = backend.shutdown(Shutdown::Both);
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = client.shutdown(Shutdown::Both);
                break;
            }
        }
    }
    let _ = c2b.join();
}
