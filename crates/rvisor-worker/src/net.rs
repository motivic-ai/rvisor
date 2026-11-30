//! The worker's virtual switch: one in-process [`Switch`] per worker, each sandbox
//! registered at spawn from what the control plane sent, its shared-memory NIC
//! handed to the warden on `--nic-socket`, and unregistered on every exit path.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch, TenantId, WorkerId};
use rvisor_ring::DEFAULT_SPIN_ITERS;
use rvisor_worker_switch::{
    AliasDirectory, DnsError, EgressBlock, EgressPolicy, InMemoryAliasDirectory,
    InMemoryLocationDirectory, LocationLookup, MonotonicClock, NicPort, RateLimits,
    SandboxRegistration, SharedMemNicPort, StandbySwitch, Switch, SwitchConfig, SwitchError,
    SwitchUpgradeError, UdpTunnelTransport, UpgradeCommitSummary, UpgradePrepareSummary,
    UpstreamResolver, derive_subkey,
};

const NIC_HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);

/// `--net*` flags of the worker personality.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetConfig {
    /// Interim: the worker is not told a sandbox's tenant, so every sandbox on this
    /// worker is placed in this one tenant. This is not tenant isolation.
    pub tenant_id: TenantId,
    /// Egress port blocks handed out one per sandbox (single machine: no port-block group).
    pub egress_blocks: Vec<(Ipv4Addr, u16, u16)>,
}

/// The NIC socket a warden started with `--nic-socket` listens on, beside its control socket.
pub fn nic_socket_path(control_socket: &Path) -> PathBuf {
    control_socket.with_extension("nic")
}

/// `--nic-socket` for a warden started on `control_socket`, when the worker has a switch.
pub fn warden_nic_args(enabled: bool, control_socket: &Path) -> Vec<OsString> {
    if !enabled {
        return Vec::new();
    }
    vec![
        "--nic-socket".into(),
        nic_socket_path(control_socket).into(),
    ]
}

struct Attached {
    egress_blocks: Vec<EgressBlock>,
}

fn build_switch_config(worker_id: WorkerId, region_id: u16, tunnel_key: [u8; 32]) -> SwitchConfig {
    SwitchConfig::new(
        worker_id,
        region_id,
        tunnel_key,
        derive_subkey(&tunnel_key, b"rvisor-worker switch policy tokens"),
    )
}

fn build_egress_blocks(cfg: &NetConfig, region_id: u16) -> Vec<EgressBlock> {
    cfg.egress_blocks
        .iter()
        .rev()
        .map(|&(public_ipv4, port_base, port_len)| EgressBlock {
            region_id,
            public_ipv4,
            port_base,
            port_len,
        })
        .collect()
}

pub struct WorkerNet {
    switch: Arc<Switch>,
    clock: Arc<WorkerClock>,
    tenant_id: TenantId,
    free_blocks: Mutex<Vec<EgressBlock>>,
    pool_configured: bool,
    attached: Mutex<HashMap<JobId, Attached>>,
    run_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl WorkerNet {
    /// Build the worker's switch and start its dataplane loop. This is the one place
    /// a `SwitchConfig` is made, and where an egress uplink plugs in.
    pub fn start(
        cfg: &NetConfig,
        worker_id: WorkerId,
        region_id: u16,
        tunnel_key: [u8; 32],
    ) -> io::Result<Self> {
        let config = build_switch_config(worker_id, region_id, tunnel_key);
        let transport = UdpTunnelTransport::bind("127.0.0.1:0".parse().expect("literal"))
            .map_err(|e| io::Error::other(format!("switch tunnel bind: {e}")))?;
        let clock = Arc::new(WorkerClock(Instant::now()));
        let switch = Switch::new(
            config,
            Arc::new(transport),
            Arc::new(InMemoryLocationDirectory::new()) as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
            Arc::new(NoUpstream) as Arc<dyn UpstreamResolver>,
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
            None,
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
        let switch = Arc::new(switch);
        let sw = Arc::clone(&switch);
        let handle = thread::Builder::new()
            .name("worker-switch".into())
            .spawn(move || sw.run())?;
        let free_blocks = build_egress_blocks(cfg, region_id);
        Ok(Self {
            switch,
            clock,
            tenant_id: cfg.tenant_id,
            free_blocks: Mutex::new(free_blocks),
            pool_configured: !cfg.egress_blocks.is_empty(),
            attached: Mutex::new(HashMap::new()),
            run_thread: Mutex::new(Some(handle)),
        })
    }

    /// Underlying [`Switch`] instance.
    pub fn switch(&self) -> &Arc<Switch> {
        &self.switch
    }

    /// Deterministic IPv6 address assigned to `job_id` by this worker's switch.
    pub fn sandbox_ipv6(&self, job_id: JobId) -> Ipv6Addr {
        self.switch.address_config().sandbox_ipv6(job_id)
    }

    /// Number of sandboxes currently tracked as attached on this worker's switch.
    pub fn attached_sandbox_count(&self) -> usize {
        self.lock_attached().len()
    }

    /// Number of free egress port blocks currently available in the pool.
    pub fn free_egress_block_count(&self) -> usize {
        self.lock_blocks().len()
    }

    /// Interim seam: the tenant of a sandbox is the worker's configured tenant.
    fn tenant_of(&self, _job_id: JobId) -> TenantId {
        self.tenant_id
    }

    /// Register `job_id` and send its NIC to the warden (process `warden_pid`) listening on
    /// `nic_socket`. Must run before the start message, which is when the warden takes the NIC.
    pub fn attach(
        &self,
        job_id: JobId,
        epoch: PlacementEpoch,
        lease_deadline: Instant,
        nic_socket: &Path,
        warden_pid: u32,
    ) -> Result<(), String> {
        let block = self.take_block()?;
        let tenant_id = self.tenant_of(job_id);
        let registered = (|| {
            let sock = connect_by(nic_socket, Instant::now() + NIC_HANDOVER_TIMEOUT)
                .map_err(|e| format!("connect warden NIC socket: {e}"))?;
            let peer = rvisor_ring::peer_cred(&sock)
                .map_err(|e| format!("warden NIC socket peer credentials: {e}"))?;
            if peer.pid as u32 != warden_pid {
                return Err(format!(
                    "warden NIC socket is held by pid {}, not by the warden (pid {warden_pid})",
                    peer.pid
                ));
            }
            let _ = sock.set_write_timeout(Some(NIC_HANDOVER_TIMEOUT));
            let port = Arc::new(
                SharedMemNicPort::send_to_peer_default(&sock)
                    .map_err(|e| format!("hand NIC to warden: {e}"))?,
            );
            self.switch
                .register_sandbox(SandboxRegistration {
                    job_id,
                    tenant_id,
                    network_id: tenant_id,
                    epoch,
                    lease_deadline_ms: self.clock.ms_at(lease_deadline),
                    egress_blocks: block.into_iter().collect(),
                    dedicated_ingress_ips: Vec::new(),
                    egress_policy: EgressPolicy::deny_all(),
                    rate_limits: RateLimits::UNLIMITED,
                    nic: Arc::clone(&port) as Arc<dyn NicPort>,
                    imported_state: None,
                })
                .map_err(|e| format!("register sandbox on switch: {e}"))?;
            Ok(())
        })();
        match registered {
            Ok(()) => {
                self.lock_attached().insert(
                    job_id,
                    Attached {
                        egress_blocks: block.into_iter().collect(),
                    },
                );
                Ok(())
            }
            Err(err) => {
                self.return_block(block);
                Err(err)
            }
        }
    }

    /// Undo [`Self::attach`]; a no-op for a job that was never attached.
    ///
    /// Works identically for sandboxes attached via [`Self::attach`] and sandboxes inherited
    /// via [`StandbyWorkerNet::commit_from_peer`].
    pub fn detach(&self, job_id: JobId) {
        let Some(a) = self.lock_attached().remove(&job_id) else {
            return;
        };
        self.switch.close_and_unregister_sandbox(job_id);
        for block in a.egress_blocks {
            self.return_block(Some(block));
        }
    }

    /// Move every attached sandbox's switch-side lease fence to `deadline`.
    pub fn renew(&self, deadline: Instant) {
        let ms = self.clock.ms_at(deadline);
        let jobs: Vec<JobId> = self.lock_attached().keys().copied().collect();
        for job_id in jobs {
            let _ = self.switch.update_lease_deadline(job_id, ms);
        }
    }

    /// **Phase 1 live self-upgrade (active switch still running):**
    /// Snapshot all live sandboxes and send their HMAC-authenticated prepare bundle plus
    /// read-only cloned `SharedMemNicPort` descriptors over `switch_sock`.
    ///
    /// This switch continues forwarding frames uninterrupted throughout Phase 1.
    pub fn prepare_live_upgrade(
        &self,
        switch_sock: &UnixStream,
    ) -> Result<UpgradePrepareSummary, SwitchUpgradeError> {
        self.switch.send_upgrade_prepare(switch_sock)
    }

    /// **Phase 2 live self-upgrade (commit handover):**
    /// Stops this switch, joins its `worker-switch` dataplane thread so no concurrent
    /// forwarding races with ring detachment, detaches every `SharedMemNicPort` WITHOUT
    /// setting `STATE_CLOSED`, sends the final commit delta over `switch_sock`, and clears
    /// local attached-sandbox tracking (now owned by the standby worker).
    pub fn commit_live_upgrade(
        &self,
        switch_sock: &UnixStream,
    ) -> Result<UpgradeCommitSummary, SwitchUpgradeError> {
        self.stop();
        let summary = self.switch.commit_upgrade_handover(switch_sock)?;
        self.lock_attached().clear();
        Ok(summary)
    }

    /// Stop the switch event loop and join the `worker-switch` dataplane thread.
    ///
    /// Idempotent: calling `stop` multiple times is safe.
    pub fn stop(&self) {
        self.switch.stop();
        if let Some(handle) = self.lock_run_thread().take() {
            let _ = handle.join();
        }
    }

    fn take_block(&self) -> Result<Option<EgressBlock>, String> {
        let block = self.lock_blocks().pop();
        if block.is_none() && self.pool_configured {
            return Err("no free egress port block in --net-egress-block pool".into());
        }
        Ok(block)
    }

    fn return_block(&self, block: Option<EgressBlock>) {
        if let Some(b) = block {
            self.lock_blocks().push(b);
        }
    }

    fn lock_blocks(&self) -> std::sync::MutexGuard<'_, Vec<EgressBlock>> {
        self.free_blocks.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_attached(&self) -> std::sync::MutexGuard<'_, HashMap<JobId, Attached>> {
        self.attached.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_run_thread(&self) -> std::sync::MutexGuard<'_, Option<thread::JoinHandle<()>>> {
        self.run_thread.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for WorkerNet {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Standby worker-side virtual switch prepared to take over all live sandboxes from an active
/// [`WorkerNet`] during live self-upgrade (`U5`).
///
/// Dropping or calling [`Self::abort`] before [`Self::commit_from_peer`] releases all cloned
/// descriptors with **zero shared-memory writes**, leaving the active worker's switch and
/// every running warden completely untouched.
pub struct StandbyWorkerNet {
    standby: StandbySwitch,
    clock: Arc<WorkerClock>,
    tenant_id: TenantId,
    configured_blocks: Vec<EgressBlock>,
    pool_configured: bool,
}

impl StandbyWorkerNet {
    /// **Phase 1 (standby receiver):** Authenticate the active worker via `SO_PEERCRED` and
    /// HMAC-SHA256 (derived from `tunnel_key`), receive the prepare bundle over `switch_sock`,
    /// and attach every sandbox's `SharedMemNicPort` in read-only standby mode (zero SHM writes).
    pub fn prepare_from_peer(
        cfg: &NetConfig,
        worker_id: WorkerId,
        region_id: u16,
        tunnel_key: [u8; 32],
        switch_sock: &UnixStream,
    ) -> Result<Self, SwitchUpgradeError> {
        let config = build_switch_config(worker_id, region_id, tunnel_key);
        let transport = UdpTunnelTransport::bind("127.0.0.1:0".parse().expect("literal"))
            .map_err(|e| SwitchUpgradeError::Switch(SwitchError::Tunnel(e)))?;
        let clock = Arc::new(WorkerClock(Instant::now()));
        let standby = StandbySwitch::recv_upgrade_prepare(
            config,
            Arc::new(transport),
            Arc::new(InMemoryLocationDirectory::new()) as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
            Arc::new(NoUpstream) as Arc<dyn UpstreamResolver>,
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
            None,
            switch_sock,
            DEFAULT_SPIN_ITERS,
        )?;
        Ok(Self {
            standby,
            clock,
            tenant_id: cfg.tenant_id,
            configured_blocks: build_egress_blocks(cfg, region_id),
            pool_configured: !cfg.egress_blocks.is_empty(),
        })
    }

    /// Number of sandboxes prepared for takeover.
    pub fn sandbox_count(&self) -> usize {
        self.standby.sandbox_count()
    }

    /// Number of shared-memory NIC ports attached in read-only standby mode.
    pub fn shm_port_count(&self) -> usize {
        self.standby.shm_port_count()
    }

    /// Abort the prepared switch upgrade and release all standby mappings with zero SHM writes.
    pub fn abort(self) {
        self.standby.abort();
    }

    /// **Phase 2 (standby commit):** Commit the prepared [`StandbySwitch`] into a live
    /// [`Switch`] using the active worker's commit delta on `switch_sock`, start its
    /// `worker-switch` dataplane thread, reconstruct attached-sandbox tracking and the
    /// remaining free egress port-block pool, and return the live [`WorkerNet`].
    pub fn commit_from_peer(
        self,
        switch_sock: &UnixStream,
    ) -> Result<WorkerNet, SwitchUpgradeError> {
        let switch = self.standby.commit_from_peer(switch_sock)?;
        let metadata = switch.attached_sandbox_metadata();
        let mut attached = HashMap::with_capacity(metadata.len());
        let mut used_blocks = HashSet::new();
        for (job_id, egress_blocks) in metadata {
            for blk in &egress_blocks {
                used_blocks.insert(*blk);
            }
            attached.insert(job_id, Attached { egress_blocks });
        }
        let free_blocks: Vec<EgressBlock> = self
            .configured_blocks
            .into_iter()
            .filter(|blk| !used_blocks.contains(blk))
            .collect();

        let switch = Arc::new(switch);
        let sw = Arc::clone(&switch);
        let handle = thread::Builder::new()
            .name("worker-switch".into())
            .spawn(move || sw.run())
            .map_err(|e| SwitchUpgradeError::Switch(SwitchError::Io(e)))?;

        Ok(WorkerNet {
            switch,
            clock: self.clock,
            tenant_id: self.tenant_id,
            free_blocks: Mutex::new(free_blocks),
            pool_configured: self.pool_configured,
            attached: Mutex::new(attached),
            run_thread: Mutex::new(Some(handle)),
        })
    }
}

/// Connect to `path` without blocking past `deadline`, even when the listener's accept
/// queue is full (a blocking `connect` would wait there with no bound).
fn connect_by(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let addr = SocketAddrUnix::new(path)?;
    loop {
        let flags = SocketFlags::NONBLOCK | SocketFlags::CLOEXEC;
        let fd = rustix::net::socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
        match rustix::net::connect(&fd, &addr) {
            Ok(()) => {
                let sock = UnixStream::from(fd);
                sock.set_nonblocking(false)?;
                return Ok(sock);
            }
            Err(rustix::io::Errno::AGAIN) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// The switch's clock, anchored where lease `Instant`s can be converted onto it.
struct WorkerClock(Instant);

impl WorkerClock {
    fn ms_at(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.0).as_millis()).unwrap_or(u64::MAX)
    }
}

impl MonotonicClock for WorkerClock {
    fn now_ms(&self) -> u64 {
        self.ms_at(Instant::now())
    }
}

/// No resolver for names outside `rvisor.internal` until egress exists.
struct NoUpstream;

impl UpstreamResolver for NoUpstream {
    fn resolve(&self, _query: &[u8], _qname: &str, _qtype: u16) -> Result<Vec<u8>, DnsError> {
        Err(DnsError::UpstreamFailure("no upstream resolver".into()))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    use rvisor_worker_switch::WardenShmNicHandle;

    use super::*;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(label: &str) -> TempDir {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-worker-net-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    #[test]
    fn the_nic_goes_only_to_the_warden_pid_the_worker_started() {
        let tmp = temp_dir("peer");
        let net = WorkerNet::start(&NetConfig::default(), 1, 0, [7; 32]).unwrap();
        let path = tmp.0.join("w.nic");
        let listener = UnixListener::bind(&path).unwrap();
        let lease = Instant::now() + Duration::from_secs(60);
        let me = std::process::id();

        let err = net
            .attach(JobId::new(1, 1), PlacementEpoch(1), lease, &path, me + 1)
            .unwrap_err();
        assert!(err.contains("not by the warden"), "{err}");
        let (mut impostor, _) = listener.accept().unwrap();
        impostor
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(
            impostor.read(&mut [0u8; 64]).unwrap(),
            0,
            "no NIC to an impostor"
        );

        net.attach(JobId::new(1, 2), PlacementEpoch(1), lease, &path, me)
            .unwrap();
        let (warden, _) = listener.accept().unwrap();
        WardenShmNicHandle::attach_from_peer_default(&warden).expect("NIC for the warden");
        net.detach(JobId::new(1, 2));
        net.stop();
    }

    #[test]
    fn a_full_accept_queue_fails_the_attach_by_the_deadline() {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

        let tmp = temp_dir("queue");
        let net = WorkerNet::start(&NetConfig::default(), 1, 0, [7; 32]).unwrap();
        let path = tmp.0.join("w.nic");
        let listener = rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        rustix::net::bind(&listener, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        rustix::net::listen(&listener, 1).unwrap();
        let mut queued = Vec::new();
        loop {
            match connect_by(&path, Instant::now()) {
                Ok(s) => {
                    queued.push(s);
                    assert!(queued.len() < 100, "the accept queue never filled");
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("unexpected connect error while filling accept queue: {e}"),
            }
        }

        let start = Instant::now();
        let lease = start + Duration::from_secs(60);
        let job = JobId::new(1, 3);
        let err = net
            .attach(job, PlacementEpoch(1), lease, &path, std::process::id())
            .unwrap_err();
        let took = start.elapsed();
        assert!(err.contains("connect warden NIC socket"), "{err}");
        assert!(
            took >= NIC_HANDOVER_TIMEOUT && took < NIC_HANDOVER_TIMEOUT + Duration::from_secs(5),
            "attach took {took:?}"
        );
        assert!(net.lock_attached().is_empty());
        assert_eq!(net.switch.registered_sandbox_count(), 0);
        drop(queued);
        drop(listener);
        net.stop();
    }
}
