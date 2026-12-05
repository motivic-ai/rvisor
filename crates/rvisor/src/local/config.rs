use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::time::Duration;

pub const DEV_DOCKER_IMAGE: &str = "rvisor-dev:arm64";

/// Maximum number of local workers allowed via `--workers <N>`.
pub const MAX_LOCAL_WORKERS: usize = 16;

/// Minimum Vivid private upper ext4 size in MiB, matching `rvisor-worker`.
pub const MIN_VIVID_UPPER_MIB: u64 = 2;

/// Maximum Vivid private upper ext4 size in MiB (`(16 << 20) - 1`), matching `rvisor-worker`.
pub const MAX_VIVID_UPPER_MIB: u64 = 16_777_215;

/// Requested local stack mode.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum LocalMode {
    /// Prefer real binaries when present and implemented; otherwise start simulator with clear banner.
    #[default]
    Auto,
    /// Strictly launch real control-plane + worker binaries (fail if missing or unimplemented).
    Real,
    /// Run the in-process Issue #4 HTTP/1.1 simulator (never conflated with a real warden).
    Sim,
}

impl LocalMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "real" => Ok(Self::Real),
            "sim" => Ok(Self::Sim),
            other => Err(format!(
                "invalid --mode `{other}`: expected `auto`, `real`, or `sim`"
            )),
        }
    }
}

/// Worker implementation to use in `--mode real`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum WorkerKind {
    /// Full `rvisor-worker` paired with `rvisor-warden` (`--worker real`).
    #[default]
    Warden,
    /// Protocol-only `rvisor-bench null-worker`.
    Null,
}

impl WorkerKind {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "warden" | "real" => Ok(Self::Warden),
            "null" => Ok(Self::Null),
            other => Err(format!(
                "invalid --worker `{other}`: expected `real` (alias `warden`) or `null`"
            )),
        }
    }
}

/// Which backend actually started.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EffectiveBackend {
    RealLocalStack,
    RealDirect,
    RealMacosDocker,
    Sim,
}

impl EffectiveBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RealLocalStack => "real (rvisor-local-stack)",
            Self::RealDirect => "real (direct orchestration)",
            Self::RealMacosDocker => "real (macOS docker rvisor-dev:arm64)",
            Self::Sim => "sim (in-process simulator — NOT a real warden)",
        }
    }

    pub const fn is_sim(self) -> bool {
        matches!(self, Self::Sim)
    }
}

/// Internet egress uplink mode passed to `rvisor-worker --egress-uplink` on `--worker real`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum EgressUplinkMode {
    /// No uplink (`--egress-uplink none`): external egress stays denied unless an edge tunnel carries it.
    None,
    /// Unprivileged host-socket uplink (`--egress-uplink host`).
    #[default]
    Host,
}

impl EgressUplinkMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "host" => Ok(Self::Host),
            other => Err(format!(
                "invalid --egress-uplink `{other}`: expected `none` or `host`"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Host => "host",
        }
    }
}

/// Validate an IPv4 or IPv6 CIDR (or bare IP address) matching `rvisor-worker` / `rvisor-worker-switch`.
pub fn validate_ip_cidr(raw: &str) -> Result<(), String> {
    let (ip_str, prefix_str) = raw
        .split_once('/')
        .map_or((raw, None), |(ip, len)| (ip, Some(len)));
    let ip: IpAddr = ip_str
        .parse()
        .map_err(|e| format!("invalid CIDR `{raw}`: {e}"))?;
    let max: u8 = if ip.is_ipv4() { 32 } else { 128 };
    if let Some(len) = prefix_str {
        let parsed = len
            .parse::<u8>()
            .ok()
            .filter(|&l| l <= max)
            .ok_or_else(|| format!("invalid CIDR `{raw}`: prefix length must be 0..={max}"))?;
        let _ = parsed;
    }
    Ok(())
}

/// Validate a `--net-egress-block` value (`<ipv4>:<port>:<count>` with `count > 0`), matching `rvisor-worker`.
pub fn validate_net_egress_block(raw: &str) -> Result<(), String> {
    let mut parts = raw.split(':');
    let ok = (|| -> Option<()> {
        let _ip: Ipv4Addr = parts.next()?.parse().ok()?;
        let _port: u16 = parts.next()?.parse().ok()?;
        let count: u16 = parts.next()?.parse().ok()?;
        (parts.next().is_none() && count > 0).then_some(())
    })()
    .is_some();
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid --net-egress-block `{raw}` (expected <ipv4>:<port>:<count> with count > 0)"
        ))
    }
}

/// Configuration options for `rvisor local up` / `rvisor local smoke`.
#[derive(Clone, Debug)]
pub struct LocalUpOptions {
    pub mode: LocalMode,
    pub worker: WorkerKind,
    /// Number of worker processes to start in real direct mode (default: 1, max: [`MAX_LOCAL_WORKERS`]).
    pub workers: usize,
    pub bind_host: IpAddr,
    pub port: u16,
    pub state_dir: Option<PathBuf>,
    pub env_file: Option<PathBuf>,
    pub addr_file: Option<PathBuf>,
    pub pid_file: Option<PathBuf>,
    /// Each started process's stdout and stderr are appended to `<label>.out` and `<label>.err` here.
    pub log_dir: Option<PathBuf>,
    pub bin_dir: Option<PathBuf>,
    pub fixtures_dir: Option<PathBuf>,
    /// Seed the pinned Ubuntu 24.04 root filesystem into the worker blob dir for `rvisor shell`.
    pub shell: bool,
    /// Optional explicit path to the Ubuntu rootfs tarball (implies `shell`).
    pub ubuntu_tarball: Option<PathBuf>,
    pub strict_g1: bool,
    pub api_key: Option<String>,
    /// Where `api_key` was read from; the env file names it instead of holding the key.
    pub api_key_file: Option<PathBuf>,
    /// Serve a non-loopback `bind_host` without a key.
    pub insecure_no_auth: bool,
    /// Mode 0600 file with what a client on another machine needs: API/RPC URLs, key, spec digest.
    pub client_env: Option<PathBuf>,
    pub startup_timeout: Duration,
    pub null_worker_capacity: u32,
    pub exit_on_stdin_eof: bool,
    /// Enable virtual-switch networking (`--net`) on spawned `rvisor-worker` processes
    /// (default: `true` for `--worker real`; ignored for `--worker null` and `--mode sim`).
    pub net: bool,
    pub edge: bool,
    pub edge_service_id: Option<String>,
    /// Internet egress uplink mode (`--egress-uplink <none|host>`); defaults to `Host` when `net` is enabled.
    pub egress_uplink: Option<EgressUplinkMode>,
    /// Additional CIDRs permitted by the host-socket uplink (`--egress-uplink-allow <cidr>`).
    pub egress_uplink_allow: Vec<String>,
    /// Additional CIDRs denied by the host-socket uplink (`--egress-uplink-deny <cidr>`).
    pub egress_uplink_deny: Vec<String>,
    /// Default tenant ID passed to `rvisor-worker --net-tenant <u64>`.
    pub net_tenant: Option<u64>,
    /// Egress port blocks passed to `rvisor-worker --net-egress-block <ip:port:n>`.
    pub net_egress_blocks: Vec<String>,
    /// Run a local `rvisor-worker --personality data` relay in front of `rvisor-infra-data` and
    /// wire real workers with `--data-worker-socket` instead of `--data-socket`.
    pub data_relay: bool,
    /// Run a local `rvisor-worker --personality pager` daemon and wire real workers with
    /// `--pager-socket` and `--pager-admin-socket` (default: `true` for `--worker real`;
    /// ignored for `--worker null` and `--mode sim`).
    pub pager: bool,
    /// Enable Vivid VM runtime on spawned real workers (auto-discovers `rvisor-vivid-monitor`
    /// and `target/fixtures/<arch>-vivid/`).
    pub vivid: bool,
    /// Optional explicit Vivid fixture directory (implies `vivid`).
    pub vivid_fixture: Option<PathBuf>,
    /// Optional explicit `rvisor-vivid-monitor` binary path (implies `vivid`).
    pub vivid_monitor_bin: Option<PathBuf>,
    /// Private upper ext4 size in MiB forwarded to `rvisor-worker --vivid-upper-mib` (implies `vivid`).
    pub vivid_upper_mib: Option<u64>,
}

impl Default for LocalUpOptions {
    fn default() -> Self {
        Self {
            mode: LocalMode::Auto,
            worker: WorkerKind::Warden,
            workers: 1,
            bind_host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            state_dir: None,
            env_file: None,
            addr_file: None,
            pid_file: None,
            log_dir: None,
            bin_dir: None,
            fixtures_dir: None,
            shell: false,
            ubuntu_tarball: None,
            strict_g1: false,
            api_key: None,
            api_key_file: None,
            insecure_no_auth: false,
            client_env: None,
            startup_timeout: Duration::from_secs(10),
            null_worker_capacity: 64,
            exit_on_stdin_eof: false,
            net: true,
            edge: false,
            edge_service_id: None,
            egress_uplink: None,
            egress_uplink_allow: Vec::new(),
            egress_uplink_deny: Vec::new(),
            net_tenant: None,
            net_egress_blocks: Vec::new(),
            data_relay: false,
            pager: true,
            vivid: false,
            vivid_fixture: None,
            vivid_monitor_bin: None,
            vivid_upper_mib: None,
        }
    }
}

impl LocalUpOptions {
    /// Effective `--egress-uplink` mode for `rvisor-worker` when networking is enabled.
    pub fn effective_egress_uplink(&self) -> Option<EgressUplinkMode> {
        self.net
            .then(|| self.egress_uplink.unwrap_or(EgressUplinkMode::Host))
    }

    /// Whether any non-default worker networking configuration was requested.
    pub fn has_custom_net_config(&self) -> bool {
        !self.net
            || self.egress_uplink.is_some()
            || !self.egress_uplink_allow.is_empty()
            || !self.egress_uplink_deny.is_empty()
            || self.net_tenant.is_some()
            || !self.net_egress_blocks.is_empty()
    }

    /// Validate worker networking flag combinations and formats.
    pub fn validate_net_options(&self) -> Result<(), String> {
        for cidr in &self.egress_uplink_allow {
            validate_ip_cidr(cidr).map_err(|e| format!("--egress-uplink-allow: {e}"))?;
        }
        for cidr in &self.egress_uplink_deny {
            validate_ip_cidr(cidr).map_err(|e| format!("--egress-uplink-deny: {e}"))?;
        }
        for block in &self.net_egress_blocks {
            validate_net_egress_block(block)?;
        }

        let has_net_subflags = self.egress_uplink.is_some()
            || !self.egress_uplink_allow.is_empty()
            || !self.egress_uplink_deny.is_empty()
            || self.net_tenant.is_some()
            || !self.net_egress_blocks.is_empty();

        if (self.mode == LocalMode::Sim || self.worker == WorkerKind::Null) && has_net_subflags {
            return Err(
                "worker networking flags (`--net`, `--egress-uplink*`, `--net-tenant`, `--net-egress-block`) require `--worker real` and are not supported with `--worker null` or `--mode sim`"
                    .to_owned(),
            );
        }

        if !self.net {
            if self.egress_uplink == Some(EgressUplinkMode::Host) {
                return Err(
                    "`--egress-uplink host` requires worker networking (cannot be combined with `--no-net`)"
                        .to_owned(),
                );
            }
            if !self.egress_uplink_allow.is_empty() || !self.egress_uplink_deny.is_empty() {
                return Err(
                    "`--egress-uplink-allow` and `--egress-uplink-deny` require worker networking and `--egress-uplink host` (cannot be combined with `--no-net`)"
                        .to_owned(),
                );
            }
            if self.net_tenant.is_some() || !self.net_egress_blocks.is_empty() {
                return Err(
                    "`--net-tenant` and `--net-egress-block` require worker networking (cannot be combined with `--no-net`)"
                        .to_owned(),
                );
            }
        } else if self.effective_egress_uplink() != Some(EgressUplinkMode::Host)
            && (!self.egress_uplink_allow.is_empty() || !self.egress_uplink_deny.is_empty())
        {
            return Err(
                "`--egress-uplink-allow` and `--egress-uplink-deny` require `--egress-uplink host`"
                    .to_owned(),
            );
        }

        Ok(())
    }

    pub(super) fn validate_edge(&self, docker: bool) -> Result<(), String> {
        if let Some(id) = &self.edge_service_id {
            if !self.edge {
                return Err("`--edge-service-id` requires `--edge`".into());
            }
            if id.len() > 256
                || id.starts_with("--")
                || id.trim() != id
                || rvisor_sdk::validate_path_segment(id, "service_id").is_err()
            {
                return Err(
                    "invalid --edge-service-id: expected a service ID usable as a URL path segment"
                        .into(),
                );
            }
        }
        if self.edge {
            if self.mode == LocalMode::Sim || self.worker == WorkerKind::Null {
                return Err("`--edge` requires a real stack with `--worker real`".into());
            }
            if !self.net {
                return Err(
                    "`--edge` requires worker networking (cannot be combined with `--no-net`)"
                        .into(),
                );
            }
            if docker {
                return Err(
                    "`--edge` is not supported via macOS Docker delegation; run the stack on Linux"
                        .into(),
                );
            }
        }
        Ok(())
    }

    /// Whether any Vivid runtime flag was requested.
    pub fn want_vivid(&self) -> bool {
        self.vivid
            || self.vivid_fixture.is_some()
            || self.vivid_monitor_bin.is_some()
            || self.vivid_upper_mib.is_some()
    }

    /// Validate a `--vivid-upper-mib` value against `rvisor-worker`'s accepted range.
    pub fn validate_vivid_upper_mib(mib: u64) -> Result<(), String> {
        if !(MIN_VIVID_UPPER_MIB..=MAX_VIVID_UPPER_MIB).contains(&mib) {
            return Err(format!(
                "invalid --vivid-upper-mib `{mib}`: expected {MIN_VIVID_UPPER_MIB}..={MAX_VIVID_UPPER_MIB} MiB"
            ));
        }
        Ok(())
    }

    pub(super) fn validate_vivid(&self, docker: bool) -> Result<(), String> {
        if let Some(mib) = self.vivid_upper_mib {
            Self::validate_vivid_upper_mib(mib)?;
        }
        if !self.want_vivid() {
            return Ok(());
        }
        if self.mode == LocalMode::Sim || self.worker == WorkerKind::Null {
            return Err(
                "`--vivid` (and `--vivid-fixture`, `--vivid-monitor-bin`, `--vivid-upper-mib`) requires `--worker real` and real mode (`--mode real` or `--mode auto`); it is not supported with `--mode sim` or `--worker null`"
                    .to_owned(),
            );
        }
        if docker {
            return Err(
                "`--vivid` is not supported via macOS Docker delegation; Vivid requires a Linux host with KVM"
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// Validate all `rvisor local up` / `rvisor local smoke` option combinations fail-fast.
    pub fn validate(&self) -> Result<(), String> {
        let docker = cfg!(target_os = "macos") && self.bin_dir.is_none();
        self.validate_edge(docker)?;
        self.validate_vivid(docker)?;
        if self.data_relay && (self.mode == LocalMode::Sim || self.worker == WorkerKind::Null) {
            return Err(
                "`--data-relay` requires `--worker real` and real mode (`--mode real` or `--mode auto`); it is not supported with `--mode sim` or `--worker null`"
                    .to_owned(),
            );
        }
        self.validate_net_options()
    }
}
