//! The worker's virtual switch: one in-process [`Switch`] per worker, each sandbox
//! registered at spawn from what the control plane sent, its shared-memory NIC
//! handed to the warden on `--nic-socket`, and unregistered on every exit path.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, MAX_MESH_MEMBERSHIPS, PlacementEpoch, TenantId, WorkerId};
use rvisor_ring::DEFAULT_SPIN_ITERS;
use rvisor_worker_switch::{
    AliasDirectory, AliasFetch, AliasResolverConfig, ApiAliasClientConfig, ApiAliasFetch,
    ApiLocationClientConfig, ApiLocationFetch, DedicatedIngressIp, DnsError, EgressBlock,
    EgressPolicy, HostSocketUplink, HostUplinkConfig, ImportAnchor, ImportedSwitch,
    InMemoryAliasDirectory, InMemoryLocationDirectory, IpCidr, LeftOutJob, LocationFetch,
    LocationLookup, LocationResolverConfig, MeshSet, MonotonicClock, NicPort, RateLimits,
    ResolvingAliasDirectory, ResolvingLocationDirectory, SandboxRegistration, SharedMemNicPort,
    StandbySwitch, Switch, SwitchConfig, SwitchError, SwitchUpgradeError, SystemUpstreamResolver,
    TunnelTransport, UdpTunnelTransport, UpgradeCommitSummary, UpgradePrepareSummary,
    UpstreamResolver, decode_and_compile, derive_subkey, intra_region_mac_key,
};

const NIC_HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum size of `--net-api-key-file` (8 KiB).
const MAX_NET_API_KEY_FILE_BYTES: usize = 8 * 1024;
/// Fixed local IPv4 address assigned to every sandbox's `eth0` (`rvisor-kernel-net::DEFAULT_LOCAL_IPV4`).
const SANDBOX_LOCAL_IPV4: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);

/// How internet-bound packets leave the worker's virtual switch (`--egress-uplink`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum EgressUplinkMode {
    /// No uplink: external egress stays denied unless an edge tunnel carries it.
    #[default]
    None,
    /// Unprivileged host-socket uplink (`HostSocketUplink`): terminates sandbox flows
    /// in a userspace TCP/UDP gateway and opens ordinary host sockets.
    Host,
}

impl EgressUplinkMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "host" => Some(Self::Host),
            _ => None,
        }
    }
}

/// `--net*` and `--egress-uplink*` flags of the worker personality.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetConfig {
    /// Tenant of a sandbox whose spawn push names none (a control plane older than
    /// `SPAWN_TENANT_PROTOCOL_VERSION`).
    pub tenant_id: TenantId,
    /// Egress port blocks handed out one per sandbox (single machine: no port-block group).
    pub egress_blocks: Vec<(Ipv4Addr, u16, u16)>,
    /// Internet egress uplink mode (`--egress-uplink <none|host>`).
    pub egress_uplink: EgressUplinkMode,
    /// Additional CIDRs permitted by the host-socket uplink (`--egress-uplink-allow <cidr>`),
    /// layered on top of `HostSocketUplink`'s default SSRF guardrails.
    pub egress_uplink_allow: Vec<IpCidr>,
    /// Additional CIDRs denied by the host-socket uplink (`--egress-uplink-deny <cidr>`),
    /// checked before `egress_uplink_allow` and built-in rules.
    pub egress_uplink_deny: Vec<IpCidr>,
    /// UDP address the switch binds for cross-host tunnel traffic (`--net-tunnel-bind <ip:port>`).
    pub tunnel_bind: SocketAddr,
    /// Regional edge tunnel addresses, with the reply fallback first (`--net-edge <ip:port>`).
    pub edge_addrs: Vec<SocketAddr>,
    /// Control-plane API address for sandbox location and alias lookups (`--net-api <ip:port>`).
    pub api_addr: Option<SocketAddr>,
    /// Bearer token file for `--net-api` (`--net-api-key-file <path>`).
    pub api_key_file: Option<PathBuf>,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            tenant_id: 0,
            egress_blocks: Vec::new(),
            egress_uplink: EgressUplinkMode::default(),
            egress_uplink_allow: Vec::new(),
            egress_uplink_deny: Vec::new(),
            tunnel_bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            edge_addrs: Vec::new(),
            api_addr: None,
            api_key_file: None,
        }
    }
}

/// The NIC socket a warden started with `--nic-socket` listens on, beside its control socket.
pub fn nic_socket_path(control_socket: &Path) -> PathBuf {
    control_socket.with_extension("nic")
}

/// `--nic-socket` and `--net-policy-enforced` for a warden started on `control_socket`,
/// when the worker has a switch.
pub fn warden_nic_args(enabled: bool, control_socket: &Path) -> Vec<OsString> {
    if !enabled {
        return Vec::new();
    }
    vec![
        "--nic-socket".into(),
        nic_socket_path(control_socket).into(),
        "--net-policy-enforced".into(),
    ]
}

struct Attached {
    egress_blocks: Vec<EgressBlock>,
}

/// Active API-backed location and alias resolvers owned by [`WorkerNet`] or [`StandbyWorkerNet`].
///
/// Dropping this handle cancels in-flight HTTP fetches and stops/joins all resolver threads so
/// neither abort paths nor error unwinds leak background threads.
struct ApiResolvers {
    location_fetch: Arc<ApiLocationFetch>,
    location_dir: Arc<ResolvingLocationDirectory>,
    alias_fetch: Arc<ApiAliasFetch>,
    alias_dir: Arc<ResolvingAliasDirectory>,
}

impl ApiResolvers {
    fn install_wake_hooks(&self, switch: &Arc<Switch>) {
        let weak_loc = Arc::downgrade(switch);
        self.location_dir.set_on_resolved(Box::new(move |job_id| {
            if let Some(sw) = weak_loc.upgrade() {
                sw.on_location_settled(job_id);
            }
        }));
        let weak_alias = Arc::downgrade(switch);
        self.alias_dir
            .set_on_resolved(Box::new(move |network_id, alias| {
                if let Some(sw) = weak_alias.upgrade() {
                    sw.on_alias_settled(network_id, alias);
                }
            }));
    }

    fn stop(&self) {
        self.location_fetch.cancel();
        self.alias_fetch.cancel();
        self.location_dir.stop();
        self.alias_dir.stop();
    }
}

impl Drop for ApiResolvers {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Read a bearer token from `--net-api-key-file` without blocking on FIFOs, rejecting
/// non-regular files, oversized files (> 8 KiB), invalid UTF-8, and empty files, and never
/// echoing file contents in error messages.
fn read_api_key_file(path: &Path) -> io::Result<String> {
    let mut open_opts = File::options();
    open_opts.read(true);
    #[cfg(target_os = "linux")]
    open_opts.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    #[cfg(not(target_os = "linux"))]
    {
        if !std::fs::metadata(path)
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("cannot stat --net-api-key-file `{}`: {err}", path.display()),
                )
            })?
            .is_file()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "--net-api-key-file `{}` must be a regular file",
                    path.display()
                ),
            ));
        }
    }
    let file = open_opts.open(path).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot read --net-api-key-file `{}`: {err}", path.display()),
        )
    })?;
    let meta = file.metadata().map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot stat --net-api-key-file `{}`: {err}", path.display()),
        )
    })?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--net-api-key-file `{}` must be a regular file",
                path.display()
            ),
        ));
    }
    let mut raw = Vec::new();
    file.take((MAX_NET_API_KEY_FILE_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("cannot read --net-api-key-file `{}`: {err}", path.display()),
            )
        })?;
    if raw.len() > MAX_NET_API_KEY_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "--net-api-key-file `{}` exceeds {MAX_NET_API_KEY_FILE_BYTES} bytes",
                path.display()
            ),
        ));
    }
    let mut text = String::from_utf8(raw).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("--net-api-key-file `{}` is not valid UTF-8", path.display()),
        )
    })?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    if text.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("--net-api-key-file `{}` must not be empty", path.display()),
        ));
    }
    Ok(text)
}

fn load_net_api_configs(
    cfg: &NetConfig,
) -> io::Result<Option<(ApiLocationClientConfig, ApiAliasClientConfig)>> {
    let Some(addr) = cfg.api_addr else {
        if cfg.api_key_file.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--net-api-key-file requires --net-api",
            ));
        }
        return Ok(None);
    };
    if let SocketAddr::V6(v6) = addr {
        match (v6.ip().is_unicast_link_local(), v6.scope_id()) {
            (true, 0) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid --net-api address: link-local IPv6 requires a nonzero numeric zone",
                ));
            }
            (false, 1..) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid --net-api address: zone is only valid on a link-local IPv6 address",
                ));
            }
            _ => {}
        }
    }
    let token = cfg
        .api_key_file
        .as_deref()
        .map(read_api_key_file)
        .transpose()?;
    let mut loc_cfg = ApiLocationClientConfig::new(addr);
    let mut alias_cfg = ApiAliasClientConfig::new(addr);
    if let Some(tok) = token {
        loc_cfg = loc_cfg.with_bearer_token(tok.clone());
        alias_cfg = alias_cfg.with_bearer_token(tok);
    }
    loc_cfg.validate().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid --net-api location client configuration: {e}"),
        )
    })?;
    alias_cfg.validate().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid --net-api alias client configuration: {e}"),
        )
    })?;
    Ok(Some((loc_cfg, alias_cfg)))
}

struct SwitchDirectories {
    locations: Arc<dyn LocationLookup>,
    aliases: Arc<dyn AliasDirectory>,
    resolvers: Option<ApiResolvers>,
}

fn build_directories(
    api_configs: Option<(ApiLocationClientConfig, ApiAliasClientConfig)>,
    clock: Arc<dyn MonotonicClock>,
) -> io::Result<SwitchDirectories> {
    match api_configs {
        None => Ok(SwitchDirectories {
            locations: Arc::new(InMemoryLocationDirectory::new()) as Arc<dyn LocationLookup>,
            aliases: Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
            resolvers: None,
        }),
        Some((loc_cfg, alias_cfg)) => {
            let location_fetch = Arc::new(ApiLocationFetch::new(loc_cfg).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("init location API client: {e}"),
                )
            })?);
            let alias_fetch = Arc::new(ApiAliasFetch::new(alias_cfg).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("init alias API client: {e}"),
                )
            })?);
            let location_dir = Arc::new(ResolvingLocationDirectory::with_clock(
                Arc::clone(&location_fetch) as Arc<dyn LocationFetch>,
                LocationResolverConfig::default(),
                Arc::clone(&clock),
            ));
            let alias_dir = Arc::new(ResolvingAliasDirectory::with_clock(
                Arc::clone(&alias_fetch) as Arc<dyn AliasFetch>,
                AliasResolverConfig::default(),
                clock,
            ));
            let locations = Arc::clone(&location_dir) as Arc<dyn LocationLookup>;
            let aliases = Arc::clone(&alias_dir) as Arc<dyn AliasDirectory>;
            Ok(SwitchDirectories {
                locations,
                aliases,
                resolvers: Some(ApiResolvers {
                    location_fetch,
                    location_dir,
                    alias_fetch,
                    alias_dir,
                }),
            })
        }
    }
}

fn build_switch_config(
    cfg: &NetConfig,
    worker_id: WorkerId,
    region_id: u16,
    tunnel_key: [u8; 32],
) -> SwitchConfig {
    let mut config = SwitchConfig::new(
        worker_id,
        region_id,
        tunnel_key,
        derive_subkey(&tunnel_key, b"rvisor-worker switch policy tokens"),
    );
    config.tunnel_crypto.intra_region_key = Some(intra_region_mac_key(&tunnel_key));
    config.authenticated_edges.extend(&cfg.edge_addrs);
    config.edge_ingress_reply_addr = cfg.edge_addrs.first().copied();
    if cfg.egress_uplink == EgressUplinkMode::Host {
        config.special_egress_allow = cfg.egress_uplink_allow.clone();
    }
    config
}

fn attach_uplink_if_configured(
    switch: &Arc<Switch>,
    egress_uplink: EgressUplinkMode,
    allow: &[IpCidr],
    deny: &[IpCidr],
) -> io::Result<Option<Arc<HostSocketUplink>>> {
    match egress_uplink {
        EgressUplinkMode::None => Ok(None),
        EgressUplinkMode::Host => {
            let uplink_cfg = HostUplinkConfig {
                allow: allow.to_vec(),
                deny: deny.to_vec(),
                ..HostUplinkConfig::default()
            };
            Ok(Some(HostSocketUplink::attach(switch, uplink_cfg).map_err(
                |e| io::Error::other(format!("attach host egress uplink: {e}")),
            )?))
        }
    }
}

fn build_upstream_dns(egress_uplink: EgressUplinkMode) -> Arc<dyn UpstreamResolver> {
    match egress_uplink {
        EgressUplinkMode::None => Arc::new(NoUpstream),
        EgressUplinkMode::Host => {
            match SystemUpstreamResolver::from_resolv_conf(Duration::from_secs(2)) {
                Ok(resolver) => Arc::new(resolver),
                Err(_) => Arc::new(NoUpstream),
            }
        }
    }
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
    api_resolvers: Option<ApiResolvers>,
    clock: Arc<WorkerClock>,
    region_id: u16,
    tenant_id: TenantId,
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

    /// The tenant the control plane named for the job, or `--net-tenant` on a session
    /// older than `SPAWN_TENANT_PROTOCOL_VERSION`, which names none.
    fn tenant_of(&self, pushed: Option<TenantId>) -> TenantId {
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
        tenant_id: Option<TenantId>,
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
        let _ = self.uplink.lock().unwrap_or_else(|e| e.into_inner()).take();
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

/// Standby worker-side virtual switch prepared to take over all live sandboxes from an active
/// [`WorkerNet`] during live self-upgrade (`U5`).
///
/// Dropping or calling [`Self::abort`] before [`Self::commit_from_peer`] releases all cloned
/// descriptors with **zero shared-memory writes**, leaving the active worker's switch and
/// every running warden completely untouched.
pub struct StandbyWorkerNet {
    standby: StandbySwitch,
    api_resolvers: Option<ApiResolvers>,
    clock: Arc<WorkerClock>,
    region_id: u16,
    tenant_id: TenantId,
    egress_uplink: EgressUplinkMode,
    egress_uplink_allow: Vec<IpCidr>,
    egress_uplink_deny: Vec<IpCidr>,
    configured_blocks: Vec<EgressBlock>,
    pool_configured: bool,
}

impl StandbyWorkerNet {
    /// **Phase 1 (standby receiver):** Authenticate the active worker via `SO_PEERCRED` and
    /// HMAC-SHA256 (derived from `tunnel_key`), receive the prepare bundle over `switch_sock`,
    /// and attach every sandbox's `SharedMemNicPort` in read-only standby mode (zero SHM writes).
    ///
    /// Inherits the active worker's UDP tunnel socket; `cfg.tunnel_bind` is not used on this path.
    pub fn prepare_from_peer(
        cfg: &NetConfig,
        worker_id: WorkerId,
        region_id: u16,
        tunnel_key: [u8; 32],
        switch_sock: &UnixStream,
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
        Ok(Self {
            standby,
            api_resolvers,
            clock,
            region_id,
            tenant_id: cfg.tenant_id,
            egress_uplink: cfg.egress_uplink,
            egress_uplink_allow: cfg.egress_uplink_allow.clone(),
            egress_uplink_deny: cfg.egress_uplink_deny.clone(),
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
        if let Some(ref resolvers) = self.api_resolvers {
            resolvers.stop();
        }
        self.standby.abort();
    }

    /// Sample the standby clock before acknowledging the handover.
    pub fn import_anchor(&self) -> ImportAnchor {
        self.standby.import_anchor()
    }

    /// **Phase 2 (standby commit):** Commit the prepared [`StandbySwitch`] into a live
    /// [`Switch`] using the active worker's commit delta on `switch_sock`, start its
    /// `worker-switch` dataplane thread, reconstruct attached-sandbox tracking and the
    /// remaining free egress port-block pool, and return the live [`WorkerNet`] and omitted jobs.
    pub fn commit_from_peer(
        self,
        switch_sock: &UnixStream,
        anchor: ImportAnchor,
    ) -> Result<(WorkerNet, Vec<LeftOutJob>), SwitchUpgradeError> {
        let ImportedSwitch { switch, left_out } =
            self.standby.commit_from_peer(switch_sock, anchor)?;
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
        if let Some(ref resolvers) = self.api_resolvers {
            resolvers.install_wake_hooks(&switch);
        }
        let uplink = attach_uplink_if_configured(
            &switch,
            self.egress_uplink,
            &self.egress_uplink_allow,
            &self.egress_uplink_deny,
        )
        .map_err(|e| SwitchUpgradeError::Switch(SwitchError::Io(e)))?;
        let sw = Arc::clone(&switch);
        let switch_thread = thread::Builder::new()
            .name("worker-switch".into())
            .spawn(move || sw.run())
            .map_err(|e| SwitchUpgradeError::Switch(SwitchError::Io(e)))?;

        let net = WorkerNet {
            switch,
            switch_thread: Mutex::new(Some(switch_thread)),
            uplink: Mutex::new(uplink),
            api_resolvers: self.api_resolvers,
            clock: self.clock,
            region_id: self.region_id,
            tenant_id: self.tenant_id,
            egress_uplink: self.egress_uplink,
            egress_uplink_allow: self.egress_uplink_allow,
            free_blocks: Mutex::new(free_blocks),
            pool_configured: self.pool_configured,
            attached: Mutex::new(attached),
        };
        Ok((net, left_out))
    }
}

impl Drop for WorkerNet {
    fn drop(&mut self) {
        self.stop();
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
    use std::net::UdpSocket;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    use rvisor_worker_switch::{
        CidrProto, CidrRule, InMemoryNicPort, MovedPayload, NetPolicySpec, NicFrame,
        NonceGenerator, PortRange, RuleAction, TunnelCrypto, TunnelFlags, TunnelHeader,
        TunnelMessageType, WardenShmNicHandle, build_ipv4_udp_packet, decode_tunnel_datagram,
        encode_moved_frame, encode_tunnel_datagram,
    };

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

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        pred()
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
            .attach(
                JobId::new(1, 1),
                None,
                0,
                [0; 4],
                PlacementEpoch(1),
                lease,
                &path,
                me + 1,
                None,
            )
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

        net.attach(
            JobId::new(1, 2),
            None,
            0,
            [0; 4],
            PlacementEpoch(1),
            lease,
            &path,
            me,
            None,
        )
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
            .attach(
                job,
                None,
                0,
                [0; 4],
                PlacementEpoch(1),
                lease,
                &path,
                std::process::id(),
                None,
            )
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

    #[test]
    fn host_egress_uplink_attaches_and_stops_cleanly() {
        let cfg = NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_uplink_allow: vec!["127.0.0.1/32".parse().unwrap()],
            egress_uplink_deny: vec!["10.0.0.0/8".parse().unwrap()],
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&cfg, 1, 0, [9; 32]).unwrap();
        let uplink = net
            .uplink
            .lock()
            .unwrap()
            .as_ref()
            .expect("host uplink attached")
            .clone();
        assert!(uplink.stats().running);
        net.stop();
        // Once both `WorkerNet` and the local `Arc` drop, the gateway thread stops and joins.
        drop(net);
        assert!(Arc::strong_count(&uplink) == 1);
        drop(uplink);
    }

    #[test]
    fn each_job_is_registered_on_its_own_network_with_its_environment_and_meshes() {
        let tmp = temp_dir("private-net");
        let lease = Instant::now() + Duration::from_secs(60);
        let me = std::process::id();
        let cfg = NetConfig {
            egress_blocks: (0..3)
                .map(|i| ("203.0.113.7".parse().unwrap(), 1024 + 64 * i, 64))
                .collect(),
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&cfg, 1, 0, [13; 32]).unwrap();
        let mesh = rvisor_protocol::MESH_ID_BIT | 5;

        let alone = JobId::new(1, 20);
        let member = JobId::new(1, 21);
        let mut wardens = Vec::new();
        for (job, environment_id, mesh_ids) in [(alone, 0, [0; 4]), (member, 3, [mesh, 0, 0, 0])] {
            let path = tmp.0.join(format!("w-{}.nic", job.sequence));
            let listener = UnixListener::bind(&path).unwrap();
            net.attach(
                job,
                Some(9),
                environment_id,
                mesh_ids,
                PlacementEpoch(1),
                lease,
                &path,
                me,
                None,
            )
            .unwrap();
            let (warden, _) = listener.accept().unwrap();
            wardens.push(WardenShmNicHandle::attach_from_peer_default(&warden).unwrap());
        }

        let switch = net.switch();
        for job in [alone, member] {
            let state = switch.export_sandbox_state(job).unwrap();
            assert_eq!(state.tenant_id, 9);
            assert_eq!(Some(state.network_id), job.private_network_id());
        }
        assert_eq!(switch.environment_id(alone), Some(0));
        assert_eq!(switch.mesh_memberships(alone), Some(MeshSet::EMPTY));
        assert_eq!(switch.environment_id(member), Some(3));
        assert_eq!(
            switch.mesh_memberships(member),
            Some(MeshSet::new(&[mesh]).unwrap())
        );

        // Refused before anything is taken: a job id with no network id, a mesh id that is
        // not one.
        let blocks = net.free_egress_block_count();
        assert_eq!(blocks, 1);
        let path = tmp.0.join("refused.nic");
        for (job, mesh_ids, expected) in [
            (JobId::new(1, 1 << 47), [0; 4], "no private network id"),
            (JobId::new(1, 22), [5, 0, 0, 0], "invalid mesh memberships"),
        ] {
            let err = net
                .attach(
                    job,
                    Some(9),
                    0,
                    mesh_ids,
                    PlacementEpoch(1),
                    lease,
                    &path,
                    me,
                    None,
                )
                .unwrap_err();
            assert!(err.contains(expected), "{err}");
        }
        assert_eq!(net.free_egress_block_count(), blocks);
        assert_eq!(net.attached_sandbox_count(), 2);

        net.detach(alone);
        net.detach(member);
        net.stop();
    }

    #[test]
    fn attach_without_policy_keeps_worker_default() {
        let tmp = temp_dir("policy-none");
        let lease = Instant::now() + Duration::from_secs(60);
        let me = std::process::id();

        for (i, cfg) in [
            NetConfig::default(),
            NetConfig {
                egress_uplink: EgressUplinkMode::Host,
                egress_uplink_allow: vec!["127.0.0.1/32".parse().unwrap()],
                ..NetConfig::default()
            },
        ]
        .into_iter()
        .enumerate()
        {
            let net = WorkerNet::start(&cfg, 1, 0, [11; 32]).unwrap();
            let expected = net.sandbox_egress_policy();
            assert_eq!(net.select_egress_policy(None).unwrap(), expected);

            let path = tmp.0.join(format!("w-{i}.nic"));
            let listener = UnixListener::bind(&path).unwrap();
            let job = JobId::new(1, 10 + i as u64);
            net.attach(
                job,
                None,
                0,
                [0; 4],
                PlacementEpoch(1),
                lease,
                &path,
                me,
                None,
            )
            .unwrap();
            let (warden, _) = listener.accept().unwrap();
            let _handle = WardenShmNicHandle::attach_from_peer_default(&warden).unwrap();

            let state = net.switch().export_sandbox_state(job).unwrap();
            assert_eq!(state.policy_digest, expected.digest());
            net.detach(job);
            net.stop();
        }
    }

    #[test]
    fn attach_with_policy_under_host_uplink_enforces_job_policy_without_widening() {
        let tmp = temp_dir("policy-host");
        let cfg = NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_uplink_allow: vec!["127.0.0.1/32".parse().unwrap()],
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&cfg, 1, 0, [12; 32]).unwrap();

        let udp_sink = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp_sink
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let allowed_port = udp_sink.local_addr().unwrap().port();
        let denied_port = if allowed_port == u16::MAX {
            allowed_port - 1
        } else {
            allowed_port + 1
        };

        let spec = NetPolicySpec {
            default_action: RuleAction::Deny,
            allow_http_host_on_port_80: false,
            cidr_rules: vec![
                CidrRule::allow(IpCidr::v4(Ipv4Addr::LOCALHOST, 32))
                    .with_proto(CidrProto::Udp)
                    .with_ports(PortRange {
                        lo: allowed_port,
                        hi: allowed_port,
                    }),
            ],
            domain_rules: Vec::new(),
        };
        let bytes = spec.encode().unwrap();
        let expected = spec.compile();
        assert_eq!(net.select_egress_policy(Some(&bytes)).unwrap(), expected);
        assert_ne!(expected.digest(), net.sandbox_egress_policy().digest());

        let path = tmp.0.join("w.nic");
        let listener = UnixListener::bind(&path).unwrap();
        let lease = Instant::now() + Duration::from_secs(60);
        let me = std::process::id();
        let job = JobId::new(1, 20);
        net.attach(
            job,
            None,
            0,
            [0; 4],
            PlacementEpoch(1),
            lease,
            &path,
            me,
            Some(&bytes),
        )
        .unwrap();
        let (warden, _) = listener.accept().unwrap();
        let mut nic = WardenShmNicHandle::attach_from_peer_default(&warden).unwrap();

        let state = net.switch().export_sandbox_state(job).unwrap();
        assert_eq!(state.policy_digest, expected.digest());

        // 127.0.0.1 is in `egress_uplink_allow`, so it passes protected-range checks,
        // yet a port outside the job's spec must still be dropped by the job's policy.
        let denied_pkt = build_ipv4_udp_packet(
            SANDBOX_LOCAL_IPV4,
            Ipv4Addr::LOCALHOST,
            40_000,
            denied_port,
            b"no",
        );
        nic.tx_send(&NicFrame::new_ip(denied_pkt)).unwrap();
        assert!(
            wait_until(Duration::from_secs(2), || {
                net.switch().stats().egress_policy_drops == 1
            }),
            "denied UDP packet was not dropped by job policy: {:?}",
            net.switch().stats()
        );

        let allowed_pkt = build_ipv4_udp_packet(
            SANDBOX_LOCAL_IPV4,
            Ipv4Addr::LOCALHOST,
            40_001,
            allowed_port,
            b"ok",
        );
        nic.tx_send(&NicFrame::new_ip(allowed_pkt)).unwrap();
        let mut buf = [0u8; 32];
        let n = udp_sink
            .recv(&mut buf)
            .expect("allowed UDP packet reaches loopback listener");
        assert_eq!(&buf[..n], b"ok");
        assert_eq!(net.switch().stats().egress_policy_drops, 1);

        net.detach(job);
        net.stop();
    }

    #[test]
    fn attach_with_policy_under_no_uplink_installs_deny_all() {
        let tmp = temp_dir("policy-no-uplink");
        let net = WorkerNet::start(&NetConfig::default(), 1, 0, [13; 32]).unwrap();

        let spec = NetPolicySpec {
            default_action: RuleAction::Allow,
            allow_http_host_on_port_80: false,
            cidr_rules: Vec::new(),
            domain_rules: Vec::new(),
        };
        let bytes = spec.encode().unwrap();
        assert_eq!(
            net.select_egress_policy(Some(&bytes)).unwrap(),
            EgressPolicy::deny_all()
        );

        let path = tmp.0.join("w.nic");
        let listener = UnixListener::bind(&path).unwrap();
        let lease = Instant::now() + Duration::from_secs(60);
        let me = std::process::id();
        let job = JobId::new(1, 30);
        net.attach(
            job,
            None,
            0,
            [0; 4],
            PlacementEpoch(1),
            lease,
            &path,
            me,
            Some(&bytes),
        )
        .unwrap();
        let (warden, _) = listener.accept().unwrap();
        let _handle = WardenShmNicHandle::attach_from_peer_default(&warden).unwrap();

        let state = net.switch().export_sandbox_state(job).unwrap();
        assert_eq!(state.policy_digest, EgressPolicy::deny_all().digest());
        assert_ne!(state.policy_digest, spec.compile().digest());

        net.detach(job);
        net.stop();
    }

    #[test]
    fn attach_with_invalid_policy_fails_without_taking_block_or_touching_socket() {
        let tmp = temp_dir("policy-invalid");
        let lease = Instant::now() + Duration::from_secs(60);
        let me = std::process::id();

        for (i, mode) in [EgressUplinkMode::None, EgressUplinkMode::Host]
            .into_iter()
            .enumerate()
        {
            let cfg = NetConfig {
                egress_uplink: mode,
                egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
                ..NetConfig::default()
            };
            let net = WorkerNet::start(&cfg, 1, 0, [14; 32]).unwrap();
            assert_eq!(net.attached_sandbox_count(), 0);
            assert_eq!(net.free_egress_block_count(), 1);

            let path = tmp.0.join(format!("w-{i}.nic"));
            let listener = UnixListener::bind(&path).unwrap();
            listener.set_nonblocking(true).unwrap();

            let err = net
                .attach(
                    JobId::new(1, 40 + i as u64),
                    None,
                    0,
                    [0; 4],
                    PlacementEpoch(1),
                    lease,
                    &path,
                    me,
                    Some(b"not-a-policy"),
                )
                .unwrap_err();
            assert!(
                err.starts_with("invalid network policy: "),
                "unexpected error: {err}"
            );
            assert_eq!(net.attached_sandbox_count(), 0);
            assert_eq!(net.switch().registered_sandbox_count(), 0);
            assert_eq!(net.free_egress_block_count(), 1);
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock,
                "invalid policy must fail before connecting to warden socket"
            );

            net.stop();
        }
    }

    #[test]
    fn tunnel_addr_reports_bound_port_from_tunnel_bind() {
        let cfg = NetConfig {
            tunnel_bind: "127.0.0.1:0".parse().unwrap(),
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&cfg, 1, 0, [15; 32]).unwrap();
        let addr = net.tunnel_addr();
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_ne!(addr.port(), 0);
        net.stop();

        // Binding to an already-occupied port fails, confirming `cfg.tunnel_bind` is used.
        let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
        let busy_cfg = NetConfig {
            tunnel_bind: occupied.local_addr().unwrap(),
            ..NetConfig::default()
        };
        assert!(WorkerNet::start(&busy_cfg, 1, 0, [15; 32]).is_err());
        drop(occupied);
    }

    #[test]
    fn bind_then_start_preserves_tunnel_addr_and_receives_datagrams() {
        let cfg = NetConfig {
            tunnel_bind: "127.0.0.1:0".parse().unwrap(),
            ..NetConfig::default()
        };
        let bound = WorkerNet::bind(&cfg).unwrap();
        let bound_addr = bound.tunnel_addr();
        assert_eq!(bound_addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_ne!(bound_addr.port(), 0);

        // Sent before the switch exists: it waits in the socket's receive buffer.
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(b"not-a-tunnel-frame", bound_addr).unwrap();

        let region_id = 3;
        let tunnel_key = [0x42; 32];
        let net = bound.start(&cfg, 1, region_id, tunnel_key).unwrap();
        assert_eq!(net.tunnel_addr(), bound_addr);

        assert!(
            wait_until(Duration::from_secs(5), || {
                net.switch().stats().crypto_auth_drops == 1
            }),
            "switch did not observe unauthenticated datagram at {bound_addr}: {:?}",
            net.switch().stats()
        );

        // A valid tunnel datagram signed with `tunnel_key` also reaches the switch.
        let crypto = TunnelCrypto {
            inter_region_key: tunnel_key,
            inter_region_key_id: 0,
            intra_region_key: None,
        };
        let nonce_gen = NonceGenerator::new();
        let hdr = TunnelHeader::unknown_sandbox(
            JobId::new(1, 99),
            0,
            PlacementEpoch(1),
            region_id.wrapping_add(1),
            region_id,
        );
        let datagram = encode_tunnel_datagram(hdr, &[], &crypto, &nonce_gen).unwrap();
        sender.send_to(&datagram, bound_addr).unwrap();
        assert!(
            wait_until(Duration::from_secs(5), || {
                net.switch().stats().tunnel_rx_datagrams == 1
            }),
            "switch did not observe authenticated tunnel datagram at {bound_addr}: {:?}",
            net.switch().stats()
        );
        assert_eq!(net.switch().stats().crypto_auth_drops, 1);

        net.stop();
    }

    const REGION: u16 = 3;
    const CLUSTER_KEY: [u8; 32] = [0x42; 32];
    const TUNNEL_JOB: JobId = JobId::new(1, 99);

    fn peer_crypto(intra_region_key: Option<[u8; 32]>) -> TunnelCrypto {
        TunnelCrypto {
            inter_region_key: [0; 32],
            inter_region_key_id: 0,
            intra_region_key,
        }
    }

    fn tunnel_packet() -> Vec<u8> {
        build_ipv4_udp_packet(
            Ipv4Addr::LOCALHOST,
            SANDBOX_LOCAL_IPV4,
            4000,
            5000,
            b"hello",
        )
    }

    fn send_peer_data(net: &WorkerNet, key: Option<[u8; 32]>) {
        let payload = tunnel_packet();
        let header = TunnelHeader::data(
            TUNNEL_JOB,
            0,
            PlacementEpoch(1),
            REGION,
            REGION,
            TunnelFlags::NONE,
            payload.len() as u32,
        );
        let wire =
            encode_tunnel_datagram(header, &payload, &peer_crypto(key), &NonceGenerator::new())
                .unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.send_to(&wire, net.tunnel_addr()).unwrap();
    }

    fn assert_tunnel_counts(net: &WorkerNet, received: u64, auth_drops: u64) {
        assert!(wait_until(Duration::from_secs(5), || {
            let stats = net.switch().stats();
            stats.tunnel_rx_datagrams + stats.crypto_auth_drops > 0
        }));
        let stats = net.switch().stats();
        assert_eq!(stats.tunnel_rx_datagrams, received);
        assert_eq!(stats.crypto_auth_drops, auth_drops);
    }

    #[test]
    fn same_region_unsigned_data_is_dropped() {
        let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
        send_peer_data(&net, None);
        assert_tunnel_counts(&net, 0, 1);
    }

    #[test]
    fn same_region_data_signed_with_derived_key_is_received() {
        let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
        send_peer_data(&net, Some(intra_region_mac_key(&CLUSTER_KEY)));
        assert_tunnel_counts(&net, 1, 0);
    }

    #[test]
    fn same_region_data_signed_with_raw_tunnel_key_is_dropped() {
        let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
        send_peer_data(&net, Some(CLUSTER_KEY));
        assert_tunnel_counts(&net, 0, 1);
    }

    #[test]
    fn same_region_data_signed_with_wrong_key_is_dropped() {
        let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
        send_peer_data(&net, Some([0x43; 32]));
        assert_tunnel_counts(&net, 0, 1);
    }

    fn move_job_with_queued_packet(
        net: &WorkerNet,
        job_id: JobId,
        target: WorkerId,
        addr: SocketAddr,
    ) {
        let (port, _) = InMemoryNicPort::pair(1);
        port.rx_enqueue(NicFrame::new_ip(tunnel_packet())).unwrap();
        net.switch()
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: 0,
                network_id: 0,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![],
                dedicated_ingress_ips: vec![],
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .unwrap();
        net.switch()
            .begin_move_out(job_id, 0, target, addr, REGION, PlacementEpoch(2))
            .unwrap();
    }

    #[test]
    fn same_region_unsigned_moved_is_dropped_before_updating_cached_location() {
        let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        move_job_with_queued_packet(&net, TUNNEL_JOB, 2, peer.local_addr().unwrap());
        let original = net.switch().cached_location(TUNNEL_JOB).unwrap();
        let moved = MovedPayload {
            new_worker_id: 3,
            new_epoch: PlacementEpoch(3),
            new_region_id: REGION,
            new_worker_addr: net.tunnel_addr(),
        };
        let wire = encode_moved_frame(TUNNEL_JOB, 0, REGION, REGION, &moved).unwrap();
        peer.send_to(&wire, net.tunnel_addr()).unwrap();
        assert_tunnel_counts(&net, 0, 1);
        assert_eq!(net.switch().stats().moved_control_received, 0);
        assert_eq!(net.switch().cached_location(TUNNEL_JOB), Some(original));
    }

    #[test]
    fn same_region_workers_sign_outbound_data_and_receive_in_both_directions() {
        let cfg = NetConfig::default();
        let first = WorkerNet::start(&cfg, 1, REGION, CLUSTER_KEY).unwrap();
        let socket = UdpSocket::bind(cfg.tunnel_bind).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        move_job_with_queued_packet(&first, TUNNEL_JOB, 2, socket.local_addr().unwrap());

        let mut buf = [0; 256];
        let (len, source) = socket.peek_from(&mut buf).unwrap();
        assert_eq!(source, first.tunnel_addr());
        let wire = &buf[..len];
        assert!(
            TunnelHeader::decode(wire)
                .unwrap()
                .flags
                .contains(TunnelFlags::AUTHENTICATED)
        );
        let (header, payload) = decode_tunnel_datagram(
            wire,
            REGION,
            &peer_crypto(Some(intra_region_mac_key(&CLUSTER_KEY))),
        )
        .unwrap();
        assert_eq!(header.msg_type, TunnelMessageType::Data);
        assert_eq!(header.job_id, TUNNEL_JOB);
        assert_eq!(payload, tunnel_packet());

        let bound = BoundWorkerNet {
            transport: UdpTunnelTransport::from_socket(socket).unwrap(),
            api_configs: None,
        };
        let second = bound.start(&cfg, 2, REGION, CLUSTER_KEY).unwrap();
        assert_tunnel_counts(&second, 1, 0);
        move_job_with_queued_packet(&second, JobId::new(1, 100), 1, first.tunnel_addr());
        assert_tunnel_counts(&first, 1, 0);
    }

    /// False when the released address stayed taken: another process can bind an ephemeral port
    /// the moment it is free (#2553).
    fn second_bind_fails_and_drop_frees_the_address() -> bool {
        let first = WorkerNet::bind(&NetConfig::default()).unwrap();
        let addr = first.tunnel_addr();
        assert_ne!(addr.port(), 0);

        let fixed_cfg = NetConfig {
            tunnel_bind: addr,
            ..NetConfig::default()
        };
        let Err(err) = WorkerNet::bind(&fixed_cfg) else {
            panic!("second bind on occupied tunnel address {addr} must fail");
        };
        assert!(
            err.to_string()
                .starts_with(&format!("switch tunnel bind {addr}: ")),
            "unexpected bind error: {err}"
        );

        // Dropping `BoundWorkerNet` without starting closes the socket. A child another test
        // forked just before holds a copy until its exec, so the address frees a moment later.
        drop(first);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match WorkerNet::bind(&fixed_cfg) {
                Ok(rebound) => {
                    assert_eq!(rebound.tunnel_addr(), addr);
                    return true;
                }
                Err(_) if Instant::now() >= deadline => return false,
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    #[test]
    fn bind_twice_on_same_address_fails_and_drop_closes_socket() {
        assert!(
            (0..3).any(|_| second_bind_fails_and_drop_frees_the_address()),
            "dropping BoundWorkerNet without start must close socket"
        );
    }

    #[test]
    fn warden_nic_args_includes_net_policy_enforced_only_when_enabled() {
        let ctrl = Path::new("/tmp/rvisor-test-w.sock");
        assert_eq!(
            warden_nic_args(true, ctrl),
            vec![
                OsString::from("--nic-socket"),
                OsString::from("/tmp/rvisor-test-w.nic"),
                OsString::from("--net-policy-enforced"),
            ]
        );
        assert!(warden_nic_args(false, ctrl).is_empty());
    }
}
