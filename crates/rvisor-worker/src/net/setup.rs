//! Configuration, CLI helpers, and component builders for the worker's virtual switch.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, ProjectId, WorkerId};
use rvisor_worker_switch::{
    AliasDirectory, AliasFetch, AliasResolverConfig, ApiAliasClientConfig, ApiAliasFetch,
    ApiLocationClientConfig, ApiLocationFetch, DnsError, EgressBlock, EgressReturn,
    HostSocketUplink, HostUplinkConfig, InMemoryAliasDirectory, InMemoryLocationDirectory, IpCidr,
    LocationFetch, LocationLookup, LocationResolverConfig, MonotonicClock, NicFrame,
    ResolvingAliasDirectory, ResolvingLocationDirectory, ReturnError, Switch, SwitchConfig,
    SystemUpstreamResolver, UpstreamResolver, derive_subkey, intra_region_mac_key,
};

/// Maximum size of `--net-api-key-file` (8 KiB).
const MAX_NET_API_KEY_FILE_BYTES: usize = 8 * 1024;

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
    /// `PROTOCOL_VERSION`).
    pub tenant_id: ProjectId,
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

/// Active API-backed location and alias resolvers owned by [`super::WorkerNet`] or
/// [`super::StandbyWorkerNet`].
///
/// Dropping this handle cancels in-flight HTTP fetches and stops/joins all resolver threads so
/// neither abort paths nor error unwinds leak background threads.
pub(super) struct ApiResolvers {
    location_fetch: Arc<ApiLocationFetch>,
    location_dir: Arc<ResolvingLocationDirectory>,
    alias_fetch: Arc<ApiAliasFetch>,
    alias_dir: Arc<ResolvingAliasDirectory>,
}

impl ApiResolvers {
    pub(super) fn install_wake_hooks(&self, switch: &Arc<Switch>) {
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

    pub(super) fn stop(&self) {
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

pub(super) fn load_net_api_configs(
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

pub(super) struct SwitchDirectories {
    pub(super) locations: Arc<dyn LocationLookup>,
    pub(super) aliases: Arc<dyn AliasDirectory>,
    pub(super) resolvers: Option<ApiResolvers>,
}

pub(super) fn build_directories(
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

pub(super) fn build_switch_config(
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

/// Deferred [`EgressReturn`] bridge allowing a standby [`HostSocketUplink`] to be
/// spawned and validated during Phase 1 (`prepare_from_peer`, before `HandoverAck::Accepted`)
/// and bound to the committed [`Switch`] infallibly in Phase 2 (`commit_from_peer`).
pub(super) struct DeferredEgressReturn {
    target: OnceLock<Weak<Switch>>,
}

impl DeferredEgressReturn {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            target: OnceLock::new(),
        })
    }

    pub(super) fn bind(&self, switch: &Arc<Switch>) {
        let _ = self.target.set(Arc::downgrade(switch));
    }
}

impl EgressReturn for DeferredEgressReturn {
    fn deliver(&self, job_id: JobId, frame: NicFrame) -> Result<(), ReturnError> {
        match self.target.get().and_then(Weak::upgrade) {
            Some(switch) => switch.deliver_egress_return(job_id, frame),
            None => Err(ReturnError::Gone),
        }
    }
}

/// Pre-spawn the configured egress uplink during Phase 1 standby preparation, parked behind
/// a [`DeferredEgressReturn`] so Phase 2 commit binds it to the committed [`Switch`] without
/// any fallible thread or `mio::Poll` allocation after `HandoverAck::Accepted`.
pub(super) fn prepare_uplink_if_configured(
    egress_uplink: EgressUplinkMode,
    allow: &[IpCidr],
    deny: &[IpCidr],
) -> io::Result<Option<(Arc<HostSocketUplink>, Arc<DeferredEgressReturn>)>> {
    match egress_uplink {
        EgressUplinkMode::None => Ok(None),
        EgressUplinkMode::Host => {
            let uplink_cfg = HostUplinkConfig {
                allow: allow.to_vec(),
                deny: deny.to_vec(),
                ..HostUplinkConfig::default()
            };
            let ret = DeferredEgressReturn::new();
            let ret_dyn: Arc<dyn EgressReturn> = Arc::clone(&ret) as Arc<dyn EgressReturn>;
            let uplink = HostSocketUplink::spawn(uplink_cfg, Arc::downgrade(&ret_dyn))
                .map_err(|e| io::Error::other(format!("prepare host egress uplink: {e}")))?;
            Ok(Some((uplink, ret)))
        }
    }
}

pub(super) fn attach_uplink_if_configured(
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

pub(super) fn build_upstream_dns(egress_uplink: EgressUplinkMode) -> Arc<dyn UpstreamResolver> {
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

pub(super) fn build_egress_blocks(cfg: &NetConfig, region_id: u16) -> Vec<EgressBlock> {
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

/// The switch's clock, anchored where lease `Instant`s can be converted onto it.
pub(super) struct WorkerClock(pub(super) Instant);

impl WorkerClock {
    pub(super) fn ms_at(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.0).as_millis()).unwrap_or(u64::MAX)
    }
}

impl MonotonicClock for WorkerClock {
    fn now_ms(&self) -> u64 {
        self.ms_at(Instant::now())
    }
}

/// Parsed endpoints advertised on `rvisor-worker-switch`'s stdout ready line.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SwitchReadyInfo {
    pub worker_id: Option<WorkerId>,
    pub region_id: Option<u16>,
    pub tunnel_addr: Option<SocketAddr>,
    pub egress_proxy_addr: Option<SocketAddr>,
    pub egress_proxy_admin_socket: Option<PathBuf>,
}

/// Parse a `rvisor-worker-switch ready ...` stdout line into [`SwitchReadyInfo`],
/// extracting optional `egress_proxy=<ip:port>` and `egress_proxy_admin=<path>` tokens.
pub fn parse_switch_ready_line(line: &str) -> Result<SwitchReadyInfo, String> {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix("rvisor-worker-switch ready") else {
        return Err("missing `rvisor-worker-switch ready` prefix".to_owned());
    };
    let mut info = SwitchReadyInfo::default();
    for token in rest.split_whitespace() {
        if let Some(v) = token.strip_prefix("worker_id=") {
            info.worker_id = Some(
                v.parse::<WorkerId>()
                    .map_err(|e| format!("invalid switch ready worker_id `{v}`: {e}"))?,
            );
        } else if let Some(v) = token.strip_prefix("region_id=") {
            info.region_id = Some(
                v.parse::<u16>()
                    .map_err(|e| format!("invalid switch ready region_id `{v}`: {e}"))?,
            );
        } else if let Some(v) = token.strip_prefix("tunnel=") {
            info.tunnel_addr = Some(
                v.parse::<SocketAddr>()
                    .map_err(|e| format!("invalid switch ready tunnel `{v}`: {e}"))?,
            );
        } else if let Some(v) = token.strip_prefix("egress_proxy=") {
            info.egress_proxy_addr = Some(
                v.parse::<SocketAddr>()
                    .map_err(|e| format!("invalid switch ready egress_proxy `{v}`: {e}"))?,
            );
        } else if let Some(v) = token.strip_prefix("egress_proxy_admin=") {
            if v.is_empty() {
                return Err("switch ready egress_proxy_admin path must not be empty".to_owned());
            }
            info.egress_proxy_admin_socket = Some(PathBuf::from(v));
        }
    }
    Ok(info)
}

/// No resolver for names outside `rvisor.internal` until egress exists.
struct NoUpstream;

impl UpstreamResolver for NoUpstream {
    fn resolve(&self, _query: &[u8], _qname: &str, _qtype: u16) -> Result<Vec<u8>, DnsError> {
        Err(DnsError::UpstreamFailure("no upstream resolver".into()))
    }
}
