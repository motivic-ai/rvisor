//! The worker's virtual switch: one in-process [`Switch`] per worker, each sandbox
//! registered at spawn from what the control plane sent, its shared-memory NIC
//! handed to the warden on `--nic-socket`, and unregistered on every exit path.

mod setup;

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, MAX_MESH_MEMBERSHIPS, PlacementEpoch, ProjectId, WorkerId};
use rvisor_ring::DEFAULT_SPIN_ITERS;
use rvisor_worker_switch::{
    ApiAliasClientConfig, ApiLocationClientConfig, DedicatedIngressIp, EgressBlock, EgressPolicy,
    EgressUplink, HostSocketUplink, ImportAnchor, ImportedSwitch, IpCidr, LeftOutJob, MeshSet,
    MonotonicClock, NicPort, RateLimits, SandboxRegistration, SharedMemNicPort, StandbySwitch,
    Switch, SwitchError, SwitchUpgradeError, TunnelTransport, UdpTunnelTransport,
    UpgradeCommitSummary, UpgradePrepareSummary, decode_and_compile,
};

use setup::{
    ApiResolvers, DeferredEgressReturn, SwitchDirectories, WorkerClock,
    attach_uplink_if_configured, build_directories, build_egress_blocks, build_switch_config,
    build_upstream_dns, load_net_api_configs, prepare_uplink_if_configured,
};
pub use setup::{
    EgressUplinkMode, NetConfig, SwitchReadyInfo, nic_socket_path, parse_switch_ready_line,
    warden_nic_args,
};

const NIC_HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);
/// Fixed local IPv4 address assigned to every sandbox's `eth0` (`rvisor-kernel-net::DEFAULT_LOCAL_IPV4`).
const SANDBOX_LOCAL_IPV4: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);

struct Attached {
    egress_blocks: Vec<EgressBlock>,
    port: Option<Arc<SharedMemNicPort>>,
}

/// Bound UDP tunnel socket for a worker's virtual switch, created before the
/// control-plane join so the worker knows its tunnel address before `JoinRequest`
/// and starts the switch once `JoinResponse` supplies the tunnel key.
///
/// Dropping a `BoundWorkerNet` without calling [`Self::start`] closes the socket
/// and leaves no background thread behind.
pub struct BoundWorkerNet {
    transport: UdpTunnelTransport,
    api_configs: Option<(ApiLocationClientConfig, ApiAliasClientConfig)>,
}

impl BoundWorkerNet {
    /// Bound UDP address of this worker's switch tunnel socket.
    pub fn tunnel_addr(&self) -> SocketAddr {
        self.transport.local_addr()
    }

    /// Build the worker's switch around this bound tunnel socket and start its
    /// dataplane loop. This is the one place a `SwitchConfig` is made, and where
    /// an egress uplink plugs in.
    pub fn start(
        self,
        cfg: &NetConfig,
        worker_id: WorkerId,
        region_id: u16,
        tunnel_key: [u8; 32],
    ) -> io::Result<WorkerNet> {
        let config = build_switch_config(cfg, worker_id, region_id, tunnel_key);
        let upstream_dns = build_upstream_dns(cfg.egress_uplink);
        let clock = Arc::new(WorkerClock(Instant::now()));
        let SwitchDirectories {
            locations,
            aliases,
            resolvers: api_resolvers,
        } = build_directories(
            self.api_configs,
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        )?;
        let switch = Switch::new(
            config,
            Arc::new(self.transport),
            locations,
            aliases,
            upstream_dns,
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
            None,
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
        let switch = Arc::new(switch);
        if let Some(ref resolvers) = api_resolvers {
            resolvers.install_wake_hooks(&switch);
        }
        let uplink = attach_uplink_if_configured(
            &switch,
            cfg.egress_uplink,
            &cfg.egress_uplink_allow,
            &cfg.egress_uplink_deny,
        )?;
        let sw = Arc::clone(&switch);
        let switch_thread = thread::Builder::new()
            .name("worker-switch".into())
            .spawn(move || sw.run())?;
        let free_blocks = build_egress_blocks(cfg, region_id);
        Ok(WorkerNet {
            switch,
            switch_thread: Mutex::new(Some(switch_thread)),
            uplink: Mutex::new(uplink),
            uplink_return: Mutex::new(None),
            api_resolvers,
            clock,
            region_id,
            tenant_id: cfg.tenant_id,
            egress_uplink: cfg.egress_uplink,
            egress_uplink_allow: cfg.egress_uplink_allow.clone(),
            free_blocks: Mutex::new(free_blocks),
            pool_configured: !cfg.egress_blocks.is_empty(),
            attached: Mutex::new(HashMap::new()),
        })
    }
}

pub struct WorkerNet {
    switch: Arc<Switch>,
    switch_thread: Mutex<Option<JoinHandle<()>>>,
    uplink: Mutex<Option<Arc<HostSocketUplink>>>,
    uplink_return: Mutex<Option<Arc<DeferredEgressReturn>>>,
    api_resolvers: Option<ApiResolvers>,
    clock: Arc<WorkerClock>,
    region_id: u16,
    tenant_id: ProjectId,
    egress_uplink: EgressUplinkMode,
    egress_uplink_allow: Vec<IpCidr>,
    free_blocks: Mutex<Vec<EgressBlock>>,
    pool_configured: bool,
    attached: Mutex<HashMap<JobId, Attached>>,
}

impl WorkerNet {
    /// Bind the worker's switch tunnel UDP socket (`cfg.tunnel_bind`) without
    /// starting the switch or spawning any thread.
    pub fn bind(cfg: &NetConfig) -> io::Result<BoundWorkerNet> {
        let api_configs = load_net_api_configs(cfg)?;
        let transport = UdpTunnelTransport::bind(cfg.tunnel_bind).map_err(|e| {
            io::Error::other(format!("switch tunnel bind {}: {e}", cfg.tunnel_bind))
        })?;
        Ok(BoundWorkerNet {
            transport,
            api_configs,
        })
    }

    /// Bind the tunnel socket, build the worker's switch, and start its dataplane loop.
    pub fn start(
        cfg: &NetConfig,
        worker_id: WorkerId,
        region_id: u16,
        tunnel_key: [u8; 32],
    ) -> io::Result<Self> {
        Self::bind(cfg)?.start(cfg, worker_id, region_id, tunnel_key)
    }

    /// Underlying [`Switch`] instance.
    pub fn switch(&self) -> &Arc<Switch> {
        &self.switch
    }

    /// Bound UDP address of this worker's switch tunnel socket.
    pub fn tunnel_addr(&self) -> SocketAddr {
        self.switch.local_tunnel_addr()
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

    /// Sample cumulative `(rx_enqueued_frames + tx_dequeued_frames)` for every attached sandbox
    /// with a locally held [`SharedMemNicPort`].
    pub fn sample_port_frame_totals(&self) -> Vec<(JobId, u64)> {
        let guard = self.lock_attached();
        let mut out = Vec::with_capacity(guard.len());
        for (&job_id, attached) in guard.iter() {
            if let Some(ref port) = attached.port {
                let st = port.stats();
                out.push((
                    job_id,
                    st.rx_enqueued_frames.saturating_add(st.tx_dequeued_frames),
                ));
            }
        }
        out
    }

    /// The tenant the control plane named for the job, or `--net-tenant` on a session
    /// older than `PROTOCOL_VERSION`, which names none.
    fn tenant_of(&self, pushed: Option<ProjectId>) -> ProjectId {
        pushed.unwrap_or(self.tenant_id)
    }

    fn sandbox_egress_policy(&self) -> EgressPolicy {
        match self.egress_uplink {
            EgressUplinkMode::None => EgressPolicy::deny_all(),
            EgressUplinkMode::Host => {
                let mut cidrs = Vec::with_capacity(self.egress_uplink_allow.len() + 2);
                cidrs.extend_from_slice(&self.egress_uplink_allow);
                cidrs.push(IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0));
                cidrs.push(IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0));
                EgressPolicy::allow_cidrs(cidrs)
            }
        }
    }

    fn select_egress_policy(&self, net_policy: Option<&[u8]>) -> Result<EgressPolicy, String> {
        let Some(bytes) = net_policy else {
            return Ok(self.sandbox_egress_policy());
        };
        let compiled =
            decode_and_compile(bytes).map_err(|e| format!("invalid network policy: {e}"))?;
        match self.egress_uplink {
            EgressUplinkMode::None => Ok(EgressPolicy::deny_all()),
            // Never widen a job's declared policy with worker-level allow rules.
            EgressUplinkMode::Host => Ok(compiled),
        }
    }

    fn sandbox_dedicated_ingress_ips(&self) -> Vec<DedicatedIngressIp> {
        match self.egress_uplink {
            EgressUplinkMode::None => Vec::new(),
            EgressUplinkMode::Host => vec![DedicatedIngressIp {
                region_id: self.region_id,
                ip: IpAddr::V4(SANDBOX_LOCAL_IPV4),
            }],
        }
    }

    /// Register `job_id` and send its NIC to the warden (process `warden_pid`) listening on
    /// `nic_socket`. Must run before the start message, which is when the warden takes the NIC.
    ///
    /// The job's home network is its own ([`JobId::private_network_id`]): it reaches another
    /// sandbox only through a mesh both are in (`mesh_ids`, zero for an unused slot), within
    /// one tenant and `environment_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn attach(
        &self,
        job_id: JobId,
        tenant_id: Option<ProjectId>,
        environment_id: u32,
        mesh_ids: [u64; MAX_MESH_MEMBERSHIPS],
        epoch: PlacementEpoch,
        lease_deadline: Instant,
        nic_socket: &Path,
        warden_pid: u32,
        net_policy: Option<&[u8]>,
    ) -> Result<(), String> {
        let egress_policy = self.select_egress_policy(net_policy)?;
        let network_id = job_id
            .private_network_id()
            .ok_or_else(|| format!("job {job_id} has no private network id"))?;
        let used_mesh_ids: Vec<u64> = mesh_ids.into_iter().filter(|&id| id != 0).collect();
        let meshes =
            MeshSet::new(&used_mesh_ids).map_err(|e| format!("invalid mesh memberships: {e}"))?;
        let block = self.take_block()?;
        let tenant_id = self.tenant_of(tenant_id);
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
                    network_id,
                    epoch,
                    lease_deadline_ms: self.clock.ms_at(lease_deadline),
                    egress_blocks: block.into_iter().collect(),
                    dedicated_ingress_ips: self.sandbox_dedicated_ingress_ips(),
                    egress_policy,
                    rate_limits: RateLimits::UNLIMITED,
                    nic: Arc::clone(&port) as Arc<dyn NicPort>,
                    imported_state: None,
                })
                .map_err(|e| format!("register sandbox on switch: {e}"))?;
            if let Err(e) = self
                .switch
                .set_mesh_memberships(job_id, environment_id, meshes)
            {
                self.switch.close_and_unregister_sandbox(job_id);
                return Err(format!("set mesh memberships on switch: {e}"));
            }
            Ok(port)
        })();
        match registered {
            Ok(port) => {
                self.lock_attached().insert(
                    job_id,
                    Attached {
                        egress_blocks: block.into_iter().collect(),
                        port: Some(port),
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
        let result = self.switch.commit_upgrade_handover(switch_sock);
        self.lock_attached().clear();
        result
    }

    /// Stop the switch event loop and join the `worker-switch` dataplane thread.
    ///
    /// Idempotent: calling `stop` multiple times is safe.
    pub fn stop(&self) {
        if let Some(ref resolvers) = self.api_resolvers {
            resolvers.stop();
        }
        self.switch.stop();
        if let Some(t) = self
            .switch_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = t.join();
        }
        if let Some(uplink) = self.uplink.lock().unwrap_or_else(|e| e.into_inner()).take() {
            uplink.stop();
        }
        let _ = self
            .uplink_return
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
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
}

impl Drop for WorkerNet {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Fault-injection mode for [`StandbyWorkerNet::prepare_from_peer_with_fault`] to exercise
/// Phase 1 rollback paths cleanly without `unsafe`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum StandbyNetPrepareFault {
    /// Normal preparation (no injected fault).
    #[default]
    None,
    /// Fail Phase 1 egress uplink preparation before `HandoverAck::Accepted`.
    FailUplinkPrepare,
    /// Fail Phase 1 `worker-switch` dataplane thread pre-spawn before `HandoverAck::Accepted`.
    FailSwitchThreadSpawn,
}

/// Standby worker-side virtual switch prepared to take over all live sandboxes from an active
/// [`WorkerNet`] during live self-upgrade (`U5`).
///
/// All fallible runtime resources (egress uplink gateway and `worker-switch` dataplane thread)
/// are pre-allocated and parked during Phase 1 (`prepare_from_peer`) BEFORE
/// `HandoverAck::Accepted` is sent. Dropping or calling [`Self::abort`] before
/// [`Self::commit_from_peer`] joins all parked threads, stops any pre-spawned uplink, and
/// releases all cloned descriptors with **zero shared-memory writes**, leaving the active
/// worker's switch and every running warden completely untouched.
type PreparedSwitchThread = (mpsc::SyncSender<Option<Arc<Switch>>>, JoinHandle<()>);

pub struct StandbyWorkerNet {
    standby: Option<StandbySwitch>,
    prepared_switch_thread: Option<PreparedSwitchThread>,
    prepared_uplink: Option<(Arc<HostSocketUplink>, Arc<DeferredEgressReturn>)>,
    api_resolvers: Option<ApiResolvers>,
    clock: Arc<WorkerClock>,
    region_id: u16,
    tenant_id: ProjectId,
    egress_uplink: EgressUplinkMode,
    egress_uplink_allow: Vec<IpCidr>,
    configured_blocks: Vec<EgressBlock>,
    pool_configured: bool,
}

impl StandbyWorkerNet {
    /// **Phase 1 (standby receiver):** Authenticate the active worker via `SO_PEERCRED` and
    /// HMAC-SHA256 (derived from `tunnel_key`), receive the prepare bundle over `switch_sock`,
    /// attach every sandbox's `SharedMemNicPort` in read-only standby mode (zero SHM writes),
    /// pre-prepare any configured egress uplink, and pre-spawn the parked `worker-switch`
    /// dataplane thread.
    ///
    /// Inherits the active worker's UDP tunnel socket; `cfg.tunnel_bind` is not used on this path.
    pub fn prepare_from_peer(
        cfg: &NetConfig,
        worker_id: WorkerId,
        region_id: u16,
        tunnel_key: [u8; 32],
        switch_sock: &UnixStream,
    ) -> Result<Self, SwitchUpgradeError> {
        Self::prepare_from_peer_with_fault(
            cfg,
            worker_id,
            region_id,
            tunnel_key,
            switch_sock,
            StandbyNetPrepareFault::None,
        )
    }

    /// Like [`Self::prepare_from_peer`], with an optional Phase 1 fault injection hook for
    /// deterministic rollback testing without `unsafe`.
    pub fn prepare_from_peer_with_fault(
        cfg: &NetConfig,
        worker_id: WorkerId,
        region_id: u16,
        tunnel_key: [u8; 32],
        switch_sock: &UnixStream,
        fault: StandbyNetPrepareFault,
    ) -> Result<Self, SwitchUpgradeError> {
        let api_configs = load_net_api_configs(cfg)
            .map_err(|e| SwitchUpgradeError::Switch(SwitchError::Io(e)))?;
        let config = build_switch_config(cfg, worker_id, region_id, tunnel_key);
        let clock = Arc::new(WorkerClock(Instant::now()));
        let SwitchDirectories {
            locations,
            aliases,
            resolvers: api_resolvers,
        } = build_directories(api_configs, Arc::clone(&clock) as Arc<dyn MonotonicClock>)
            .map_err(|e| SwitchUpgradeError::Switch(SwitchError::Io(e)))?;
        let standby = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
            config,
            locations,
            aliases,
            build_upstream_dns(cfg.egress_uplink),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
            None,
            switch_sock,
            DEFAULT_SPIN_ITERS,
        )?;
        for (job_id, network_id) in standby.prepared_home_networks() {
            if job_id.private_network_id() != Some(network_id) {
                return Err(SwitchUpgradeError::HomeNetworkMismatch { job_id, network_id });
            }
        }

        if fault == StandbyNetPrepareFault::FailUplinkPrepare {
            return Err(SwitchUpgradeError::Switch(SwitchError::Io(
                io::Error::other("injected Phase 1 egress uplink preparation failure"),
            )));
        }
        let prepared_uplink = prepare_uplink_if_configured(
            cfg.egress_uplink,
            &cfg.egress_uplink_allow,
            &cfg.egress_uplink_deny,
        )
        .map_err(|e| SwitchUpgradeError::Switch(SwitchError::Io(e)))?;

        if fault == StandbyNetPrepareFault::FailSwitchThreadSpawn {
            if let Some((uplink, ret)) = prepared_uplink {
                uplink.stop();
                drop(uplink);
                drop(ret);
            }
            return Err(SwitchUpgradeError::Switch(SwitchError::Io(
                io::Error::other("injected Phase 1 worker-switch thread spawn failure"),
            )));
        }
        let (switch_tx, switch_rx) = mpsc::sync_channel::<Option<Arc<Switch>>>(1);
        let switch_thread =
            match thread::Builder::new()
                .name("worker-switch".into())
                .spawn(move || {
                    if let Ok(Some(sw)) = switch_rx.recv() {
                        sw.run();
                    }
                }) {
                Ok(handle) => handle,
                Err(err) => {
                    if let Some((uplink, ret)) = prepared_uplink {
                        uplink.stop();
                        drop(uplink);
                        drop(ret);
                    }
                    return Err(SwitchUpgradeError::Switch(SwitchError::Io(err)));
                }
            };

        Ok(Self {
            standby: Some(standby),
            prepared_switch_thread: Some((switch_tx, switch_thread)),
            prepared_uplink,
            api_resolvers,
            clock,
            region_id,
            tenant_id: cfg.tenant_id,
            egress_uplink: cfg.egress_uplink,
            egress_uplink_allow: cfg.egress_uplink_allow.clone(),
            configured_blocks: build_egress_blocks(cfg, region_id),
            pool_configured: !cfg.egress_blocks.is_empty(),
        })
    }

    /// Number of sandboxes prepared for takeover.
    pub fn sandbox_count(&self) -> usize {
        self.standby
            .as_ref()
            .map_or(0, StandbySwitch::sandbox_count)
    }

    /// Number of shared-memory NIC ports attached in read-only standby mode.
    pub fn shm_port_count(&self) -> usize {
        self.standby
            .as_ref()
            .map_or(0, StandbySwitch::shm_port_count)
    }

    fn cleanup(&mut self) {
        if let Some(ref resolvers) = self.api_resolvers {
            resolvers.stop();
        }
        if let Some((tx, handle)) = self.prepared_switch_thread.take() {
            let _ = tx.send(None);
            drop(tx);
            let _ = handle.join();
        }
        if let Some((uplink, ret)) = self.prepared_uplink.take() {
            uplink.stop();
            drop(uplink);
            drop(ret);
        }
        if let Some(standby) = self.standby.take() {
            standby.abort();
        }
    }

    /// Abort the prepared switch upgrade, join all pre-spawned threads, and release all standby
    /// mappings with zero SHM writes.
    pub fn abort(mut self) {
        self.cleanup();
    }

    /// Sample the standby clock before acknowledging the handover.
    pub fn import_anchor(&self) -> ImportAnchor {
        self.standby
            .as_ref()
            .expect("StandbyWorkerNet already consumed")
            .import_anchor()
    }

    /// **Phase 2 (standby commit):** Commit the prepared [`StandbySwitch`] into a live
    /// [`Switch`] using the active worker's commit delta on `switch_sock`, hand the committed
    /// switch to the pre-spawned `worker-switch` dataplane thread and pre-prepared egress uplink,
    /// reconstruct attached-sandbox tracking and the remaining free egress port-block pool, and
    /// return the live [`WorkerNet`] and omitted jobs.
    pub fn commit_from_peer(
        mut self,
        switch_sock: &UnixStream,
        anchor: ImportAnchor,
    ) -> Result<(WorkerNet, Vec<LeftOutJob>), SwitchUpgradeError> {
        let standby = self
            .standby
            .take()
            .expect("StandbyWorkerNet already consumed");
        let ImportedSwitch { switch, left_out } = standby.commit_from_peer(switch_sock, anchor)?;
        let metadata = switch.attached_sandbox_metadata();
        let mut attached = HashMap::with_capacity(metadata.len());
        let mut used_blocks = HashSet::new();
        for (job_id, egress_blocks) in metadata {
            for blk in &egress_blocks {
                used_blocks.insert(*blk);
            }
            attached.insert(
                job_id,
                Attached {
                    egress_blocks,
                    port: None,
                },
            );
        }
        let free_blocks: Vec<EgressBlock> = std::mem::take(&mut self.configured_blocks)
            .into_iter()
            .filter(|blk| !used_blocks.contains(blk))
            .collect();

        let switch = Arc::new(switch);
        let api_resolvers = self.api_resolvers.take();
        if let Some(ref resolvers) = api_resolvers {
            resolvers.install_wake_hooks(&switch);
        }
        let (uplink, uplink_return) = match self.prepared_uplink.take() {
            Some((uplink, ret)) => {
                ret.bind(&switch);
                switch
                    .set_egress_uplink(Arc::clone(&uplink) as Arc<dyn EgressUplink>)
                    .map_err(SwitchUpgradeError::Switch)?;
                (Some(uplink), Some(ret))
            }
            None => (None, None),
        };
        let (switch_tx, switch_thread) = self
            .prepared_switch_thread
            .take()
            .expect("StandbyWorkerNet missing pre-spawned switch thread");
        let _ = switch_tx.send(Some(Arc::clone(&switch)));
        drop(switch_tx);

        let net = WorkerNet {
            switch,
            switch_thread: Mutex::new(Some(switch_thread)),
            uplink: Mutex::new(uplink),
            uplink_return: Mutex::new(uplink_return),
            api_resolvers,
            clock: Arc::clone(&self.clock),
            region_id: self.region_id,
            tenant_id: self.tenant_id,
            egress_uplink: self.egress_uplink,
            egress_uplink_allow: std::mem::take(&mut self.egress_uplink_allow),
            free_blocks: Mutex::new(free_blocks),
            pool_configured: self.pool_configured,
            attached: Mutex::new(attached),
        };
        Ok((net, left_out))
    }
}

impl Drop for StandbyWorkerNet {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Connect to `path` without blocking past `deadline`, even when the listener's accept
/// queue is full (a blocking `connect` would wait there with no bound).
pub(crate) fn connect_by(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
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

#[cfg(test)]
mod tests;
