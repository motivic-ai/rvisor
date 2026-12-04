//! Local stack orchestrator for `rvisor local up` (and `rvisor up`) and `rvisor local smoke`.
//!
//! Supports:
//! - `--mode real`: delegates to `rvisor-local-stack` if available, or directly orchestrates
//!   `rvisor-infra-scheduler`, `rvisor-infra-api`, and `rvisor-worker` (or `rvisor-bench null-worker`
//!   with `--worker null`), with `rvisor-dev:arm64` Docker delegation on macOS.
//! - `--mode sim`: launches the in-process Issue #4 HTTP/1.1 simulator with unmistakable banner.
//! - `--mode auto` (default): uses `--mode real` when real binaries are ready, or clearly logs why
//!   real binaries are unavailable/stubbed and runs `--mode sim`.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hex_encode};
use rvisor_image::{ImageConfig, IngestOptions, ingest_rootfs_tar};
use rvisor_sdk::{
    Client, ClientConfig, CreateSandboxRequest, Digest, ExecRequest, ForkRequest, JobTier,
    JsonObject, JsonValue, PreemptionOutcome, SnapshotMode, SnapshotRequest, TerminateOutcome,
    WaitOptions, generate_request_id,
};

use crate::sim::{SimConfig, SimServer};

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

    fn validate_edge(&self, docker: bool) -> Result<(), String> {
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

    fn validate_vivid(&self, docker: bool) -> Result<(), String> {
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

/// Unique temporary directory deleted automatically on [`Drop`].
pub struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    pub fn new(prefix: &str) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(env::temp_dir())?;
        loop {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn remove(mut self) -> io::Result<()> {
        fs::remove_dir_all(std::mem::take(&mut self.path))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII child process guard. On Unix the child leads its own process group, and [`Drop`]
/// kills that group (so a worker's wardens go with it) before reaping the tracked PID.
pub struct ChildGuard {
    finish_on_term: bool,
    label: String,
    child: Option<Child>,
    _stdin: Option<std::process::ChildStdin>,
    stdout_buf: Arc<Mutex<String>>,
    stderr_buf: Arc<Mutex<String>>,
}

impl ChildGuard {
    pub fn spawn(
        cmd: &mut Command,
        label: impl Into<String>,
        log_dir: Option<&Path>,
    ) -> Result<Self, String> {
        Self::spawn_inner(cmd, label, log_dir, false)
    }

    /// Spawn a child with a piped stdin handle kept open for the lifetime of the guard.
    ///
    /// Used for daemons (such as `rvisor-worker --personality data`) whose supervisor lifecycle
    /// exits cleanly when stdin reaches EOF.
    pub fn spawn_with_stdin(
        cmd: &mut Command,
        label: impl Into<String>,
        log_dir: Option<&Path>,
    ) -> Result<Self, String> {
        Self::spawn_inner(cmd, label, log_dir, true)
    }

    fn spawn_inner(
        cmd: &mut Command,
        label: impl Into<String>,
        log_dir: Option<&Path>,
        keep_stdin_open: bool,
    ) -> Result<Self, String> {
        let label = label.into();
        let logs = log_dir
            .map(|dir| open_child_logs(dir, &label))
            .transpose()?;
        Self::spawn_with_logs(cmd, label, logs, keep_stdin_open)
    }

    fn spawn_with_logs(
        cmd: &mut Command,
        label: String,
        logs: Option<(fs::File, fs::File)>,
        keep_stdin_open: bool,
    ) -> Result<Self, String> {
        let (out_log, err_log) = match logs {
            Some((out, err)) => (Some(out), Some(err)),
            None => (None, None),
        };
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(cmd, 0);
        let mut child = cmd
            .stdin(if keep_stdin_open {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn `{label}`: {e}"))?;

        let stdin_pipe = if keep_stdin_open {
            child.stdin.take()
        } else {
            None
        };
        let stdout_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf = Arc::new(Mutex::new(String::new()));

        if let Some(stdout) = child.stdout.take() {
            let sink = Arc::clone(&stdout_buf);
            thread::spawn(move || drain_pipe(stdout, sink, out_log));
        }
        if let Some(stderr) = child.stderr.take() {
            let sink = Arc::clone(&stderr_buf);
            thread::spawn(move || drain_pipe(stderr, sink, err_log));
        }

        Ok(Self {
            finish_on_term: false,
            label,
            child: Some(child),
            _stdin: stdin_pipe,
            stdout_buf,
            stderr_buf,
        })
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(c) => c.try_wait(),
            None => Ok(None),
        }
    }

    #[cfg(unix)]
    fn running_null_worker(&mut self) -> Option<&Child> {
        if !self.finish_on_term {
            return None;
        }
        if self.child.as_mut()?.try_wait().ok()?.is_some() {
            self.child = None;
        }
        self.child.as_ref()
    }

    pub fn stdout_snapshot(&self) -> String {
        self.stdout_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn stderr_snapshot(&self) -> String {
        self.stderr_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", child.id())])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn check_log_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create log directory `{}`: {e}", dir.display()))?;
    let probe = dir.join(format!(".probe.{}", std::process::id()));
    fs::File::create(&probe)
        .map_err(|e| format!("log directory `{}` is not writable: {e}", dir.display()))?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn open_child_logs(dir: &Path, label: &str) -> Result<(fs::File, fs::File), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create log directory `{}`: {e}", dir.display()))?;
    let mut name: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if name.chars().all(|c| c == '.') {
        name = "child".to_owned();
    }
    let open = |ext: &str| {
        let path = dir.join(format!("{name}.{ext}"));
        std::os::unix::fs::OpenOptionsExt::mode(
            fs::OpenOptions::new().append(true).create(true),
            0o600,
        )
        .open(&path)
        .map_err(|e| format!("failed to open `{}`: {e}", path.display()))
    };
    Ok((open("out")?, open("err")?))
}

const DRAIN_CHUNK_BYTES: usize = 64 * 1024;
const TAIL_MAX_BYTES: usize = 32 * 1024;
const TAIL_KEEP_BYTES: usize = 16 * 1024;

fn drain_pipe<R: Read>(pipe: R, sink: Arc<Mutex<String>>, mut log: Option<fs::File>) {
    let mut reader = BufReader::new(pipe);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match (&mut reader)
            .take(DRAIN_CHUNK_BYTES as u64)
            .read_until(b'\n', &mut raw)
        {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Some(file) = log.as_mut() {
                    let _ = file.write_all(&raw);
                }
                let chunk = String::from_utf8_lossy(&raw);
                let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
                guard.push_str(&chunk);
                if guard.len() > TAIL_MAX_BYTES {
                    let cut = guard.ceil_char_boundary(guard.len() - TAIL_KEEP_BYTES);
                    guard.drain(..cut);
                }
            }
        }
    }
}

/// RAII guard for a macOS Docker container tracked via `--cidfile`.
struct DockerCidGuard {
    cid_file: PathBuf,
}

impl Drop for DockerCidGuard {
    fn drop(&mut self) {
        if let Ok(cid) = fs::read_to_string(&self.cid_file) {
            let trimmed = cid.trim();
            if !trimmed.is_empty() {
                let _ = Command::new("docker")
                    .args(["rm", "-f", trimmed])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
        let _ = fs::remove_file(&self.cid_file);
    }
}

struct PidFileGuard(PathBuf);

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Format tracked child processes as JSON lines: `{"name": "<role>", "pid": <n>}\n`.
pub fn format_pid_file_lines<'a, I>(entries: I) -> String
where
    I: IntoIterator<Item = (&'a str, u32)>,
{
    let mut out = String::new();
    for (name, pid) in entries {
        let escaped = JsonValue::from(name).to_json_string();
        out.push_str(&format!("{{\"name\": {escaped}, \"pid\": {pid}}}\n"));
    }
    out
}

/// Specification of a `docker run` invocation for macOS real-mode delegation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DockerCommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub api_addr: SocketAddr,
}

/// Build the `docker run` command specification used on macOS to delegate `--mode real`
/// into the `rvisor-dev:arm64` Linux container.
pub fn build_macos_docker_spec(
    workspace_root: &Path,
    host_port: u16,
    cid_file: &Path,
    worker: WorkerKind,
) -> Result<DockerCommandSpec, String> {
    let actual_port = if host_port == 0 {
        pick_ephemeral_port()?
    } else {
        host_port
    };
    let worker_flag = match worker {
        WorkerKind::Warden => "warden",
        WorkerKind::Null => "null",
    };

    let args = vec![
        "run".to_owned(),
        "--rm".to_owned(),
        "--platform".to_owned(),
        "linux/arm64".to_owned(),
        "--cidfile".to_owned(),
        cid_file.display().to_string(),
        "-p".to_owned(),
        format!("127.0.0.1:{actual_port}:{actual_port}"),
        "-v".to_owned(),
        format!("{}:/work", workspace_root.display()),
        "-w".to_owned(),
        "/work".to_owned(),
        "-e".to_owned(),
        "CARGO_TARGET_DIR=/work/target/linux-arm64".to_owned(),
        DEV_DOCKER_IMAGE.to_owned(),
        "cargo".to_owned(),
        "run".to_owned(),
        "-p".to_owned(),
        "rvisor".to_owned(),
        "--".to_owned(),
        "local".to_owned(),
        "up".to_owned(),
        "--mode".to_owned(),
        "real".to_owned(),
        "--worker".to_owned(),
        worker_flag.to_owned(),
        "--bind-host".to_owned(),
        "0.0.0.0".to_owned(),
        "--port".to_owned(),
        actual_port.to_string(),
        // Published only on the host's loopback (`-p 127.0.0.1:...` above).
        "--insecure-no-auth".to_owned(),
    ];

    Ok(DockerCommandSpec {
        program: "docker".to_owned(),
        args,
        api_addr: SocketAddr::from(([127, 0, 0, 1], actual_port)),
    })
}

fn pick_ephemeral_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("failed to allocate ephemeral port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("failed to read ephemeral port: {e}"))?
        .port();
    Ok(port)
}

/// Install process-wide Unix `SIGTERM` and `SIGINT` handlers that set the returned
/// flag to `true`, allowing `rvisor local up` to exit cleanly and drop every tracked
/// [`ChildGuard`] (killing and reaping all spawned child PIDs without killing by name).
pub fn install_termination_flag() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    {
        let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&flag));
        let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&flag));
    }
    flag
}

/// Running local stack handle. Dropping this handle reaps every child PID and cleans up
/// any temporary state directory created by `LocalStack::start`.
pub struct LocalStack {
    edge: Option<LocalEdge>,
    api_addr: SocketAddr,
    api_url: String,
    rpc_addr: Option<SocketAddr>,
    rpc_url: Option<String>,
    data_addr: Option<SocketAddr>,
    data_url: Option<String>,
    data_socket: Option<PathBuf>,
    data_worker_socket: Option<PathBuf>,
    guest: Option<LocalGuest>,
    shell_guest: Option<LocalShellGuest>,
    vivid: Option<VividWorkerWiring>,
    api_key_file: Option<PathBuf>,
    /// The API's URL when it serves beyond loopback without a key.
    exposed_without_auth: Option<String>,
    backend: EffectiveBackend,
    strict_g1: bool,
    state_dir: PathBuf,
    // Drop order is declaration order: stop worker/data-relay/api/scheduler/data children
    // before closing the data Unix socket bridge / unlinking the data-worker socket and
    // removing temp dirs.
    children: Vec<ChildGuard>,
    _pid_file_guard: Option<PidFileGuard>,
    _data_bridge: Option<DataUnixBridge>,
    _data_worker_socket_guard: Option<UnixSocketPathGuard>,
    _docker_cid: Option<DockerCidGuard>,
    sim: Option<SimServer>,
    _owned_temp_dir: Option<TempDirGuard>,
}

impl LocalStack {
    /// Start the local stack according to `opts`.
    pub fn start(opts: &LocalUpOptions) -> Result<Self, String> {
        Self::start_with_shutdown(opts, None)
    }

    /// Start the local stack according to `opts`, aborting cleanly and reaping any
    /// already-spawned children if `shutdown` becomes `true` during startup.
    pub fn start_with_shutdown(
        opts: &LocalUpOptions,
        shutdown: Option<&AtomicBool>,
    ) -> Result<Self, String> {
        if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err("interrupted by shutdown signal before startup".to_owned());
        }
        if opts.workers == 0 || opts.workers > MAX_LOCAL_WORKERS {
            return Err(format!(
                "invalid --workers `{}`: must be between 1 and {MAX_LOCAL_WORKERS}",
                opts.workers
            ));
        }
        if !opts.bind_host.is_loopback() && opts.api_key.is_none() && !opts.insecure_no_auth {
            return Err(format!(
                "refusing to serve the API on {} beyond loopback without a key; pass --api-key-file <path> (or --insecure-no-auth)",
                opts.bind_host
            ));
        }
        let want_shell = opts.shell || opts.ubuntu_tarball.is_some();
        if want_shell && opts.mode != LocalMode::Sim && opts.worker == WorkerKind::Null {
            return Err(
                "`--shell` requires `--worker real` (or `--mode sim`); the null worker cannot boot Ubuntu"
                    .to_owned(),
            );
        }
        opts.validate()?;
        if opts.edge {
            check_edge_capability(
                &fs::read_to_string("/proc/thread-self/status").unwrap_or_default(),
            )?;
        }
        let (state_dir, owned_temp_dir) = match &opts.state_dir {
            Some(dir) => {
                fs::create_dir_all(dir).map_err(|e| {
                    format!("failed to create state directory `{}`: {e}", dir.display())
                })?;
                (dir.clone(), None)
            }
            None => {
                let guard = TempDirGuard::new("rvisor-local")
                    .map_err(|e| format!("failed to create temp state directory: {e}"))?;
                let path = guard.path().to_path_buf();
                (path, Some(guard))
            }
        };

        let mut edge_opts;
        let opts = if opts.edge && opts.api_key.is_none() {
            let path = opts
                .api_key_file
                .clone()
                .unwrap_or_else(|| state_dir.join("api.key"));
            create_api_key_file_if_missing(&path)?;
            edge_opts = opts.clone();
            edge_opts.api_key =
                Some(rvisor_sdk::read_api_key_file(&path).map_err(|e| e.to_string())?);
            edge_opts.api_key_file = Some(path);
            &edge_opts
        } else {
            opts
        };

        if let Some(dir) = &opts.log_dir {
            check_log_dir(dir)?;
        }

        let mut stack = match opts.mode {
            LocalMode::Sim => Self::start_sim(opts, state_dir, owned_temp_dir)?,
            LocalMode::Real => Self::start_real(opts, state_dir, owned_temp_dir, shutdown)?,
            LocalMode::Auto => match Self::try_start_real_for_auto(opts, &state_dir, shutdown) {
                Ok(real_parts) => {
                    let rpc_url = real_parts.rpc_url();
                    let data_url = real_parts.data_addr.map(|a| a.to_string());
                    Self {
                        edge: real_parts.edge,
                        api_addr: real_parts.api_addr,
                        api_url: format!("http://{}", real_parts.api_addr),
                        rpc_addr: real_parts.rpc_addr,
                        rpc_url,
                        data_addr: real_parts.data_addr,
                        data_url,
                        data_socket: real_parts.data_socket,
                        data_worker_socket: real_parts.data_worker_socket,
                        guest: real_parts.guest,
                        shell_guest: real_parts.shell_guest,
                        vivid: real_parts.vivid,
                        api_key_file: None,
                        exposed_without_auth: None,
                        backend: real_parts.backend,
                        strict_g1: opts.strict_g1,
                        state_dir,
                        children: real_parts.children,
                        _pid_file_guard: None,
                        _data_bridge: real_parts.data_bridge,
                        _data_worker_socket_guard: real_parts.data_worker_socket_guard,
                        _docker_cid: real_parts.docker_cid,
                        sim: None,
                        _owned_temp_dir: owned_temp_dir,
                    }
                }
                Err(reason) => {
                    if shutdown.is_some_and(|s| s.load(Ordering::Acquire))
                        || opts.data_relay
                        || opts.edge
                        || opts.want_vivid()
                    {
                        return Err(reason);
                    }
                    eprintln!(
                        "[rvisor local] real stack binaries not ready ({reason}); falling back to SIMULATOR mode."
                    );
                    Self::start_sim(opts, state_dir, owned_temp_dir)?
                }
            },
        };

        // Start `rvisor-infra-data` natively for simulator and `rvisor-local-stack` modes
        // (`RealDirect` already starts it before spawning workers so it can wire `--data-socket`).
        if matches!(
            stack.backend,
            EffectiveBackend::Sim | EffectiveBackend::RealLocalStack
        ) && let Some((data_addr, data_child)) =
            try_start_data_service(opts, &stack.state_dir, shutdown)?
        {
            stack.data_addr = Some(data_addr);
            stack.data_url = Some(data_addr.to_string());
            stack.children.push(data_child);
        }

        stack.api_key_file = opts
            .api_key_file
            .as_deref()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
        stack.exposed_without_auth = (!opts.bind_host.is_loopback() && opts.api_key.is_none())
            .then(|| client_api_url(opts.bind_host, stack.api_addr));

        // Write --pid-file before --addr-file/--env-file because harnesses poll --env-file for readiness.
        if let Some(ref pid_file) = opts.pid_file {
            let content = format_pid_file_lines(
                stack
                    .children
                    .iter()
                    .filter_map(|c| c.pid().map(|pid| (c.label(), pid))),
            );
            write_file_atomic(pid_file, &content)?;
            stack._pid_file_guard = Some(PidFileGuard(pid_file.clone()));
        }

        // Atomically write requested --addr-file and --env-file.
        if let Some(ref addr_file) = opts.addr_file {
            write_file_atomic(addr_file, &format!("{}\n", stack.api_addr))?;
        }
        if let Some(ref env_file) = opts.env_file {
            write_env_file(env_file, &stack, opts.api_key.as_deref())?;
        }
        if let Some(ref client_env) = opts.client_env {
            let mut content = format!(
                "RVISOR_API_URL={}\n",
                client_api_url(opts.bind_host, stack.api_addr)
            );
            if let Some(rpc_addr) = stack.rpc_addr {
                content.push_str(&format!(
                    "RVISOR_RPC_URL={}\n",
                    client_rpc_url(opts.bind_host, rpc_addr)
                ));
            }
            if let Some(ref key) = opts.api_key {
                content.push_str(&format!("RVISOR_API_KEY={key}\n"));
            }
            if let Some(ref guest) = stack.guest {
                content.push_str(&format!(
                    "RVISOR_SPEC_DIGEST={}\n",
                    hex_encode(&guest.spec_digest)
                ));
            }
            if let Some(ref shell) = stack.shell_guest {
                content.push_str(&shell.env_lines());
            }
            write_file_atomic(client_env, &content)?;
            eprintln!(
                "[rvisor local] wrote the client's URL, key and spec digest to {}",
                client_env.display()
            );
        }

        // Reverse child order so drop terminates worker -> api -> scheduler cleanly.
        stack.children.reverse();
        Ok(stack)
    }

    pub fn api_addr(&self) -> SocketAddr {
        self.api_addr
    }

    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    /// `rvrp://` endpoint of `rvisor-infra-api --rpc-listen` (real direct mode only).
    pub fn rpc_url(&self) -> Option<&str> {
        self.rpc_url.as_deref()
    }

    pub fn data_addr(&self) -> Option<SocketAddr> {
        self.data_addr
    }

    pub fn data_url(&self) -> Option<&str> {
        self.data_url.as_deref()
    }

    /// Host Unix domain socket bridged to `rvisor-infra-data` and passed to real `rvisor-worker`
    /// processes via `--data-socket` so sandboxes receive `/run/rvisor/data` out of the box.
    pub fn data_socket(&self) -> Option<&Path> {
        self.data_socket.as_deref()
    }

    /// Host Unix domain socket served by `rvisor-worker --personality data` (`--data-relay`) and
    /// passed to real `rvisor-worker` processes via `--data-worker-socket`.
    pub fn data_worker_socket(&self) -> Option<&Path> {
        self.data_worker_socket.as_deref()
    }

    pub fn backend(&self) -> EffectiveBackend {
        self.backend
    }

    /// Cold-boot guest seeded into the worker blob dir (`--worker real` only).
    pub fn guest(&self) -> Option<&LocalGuest> {
        self.guest.as_ref()
    }

    /// Ubuntu interactive shell guest seeded into the worker blob dir (`--shell` with `--worker real`).
    pub fn shell_guest(&self) -> Option<&LocalShellGuest> {
        self.shell_guest.as_ref()
    }

    /// Vivid VM runtime wiring configured on spawned real workers (`--vivid` with `--worker real`).
    pub fn vivid(&self) -> Option<&VividWorkerWiring> {
        self.vivid.as_ref()
    }

    pub fn strict_g1(&self) -> bool {
        self.strict_g1
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Print the startup banner (stderr) and canonical `RVISOR_API_URL=...` (and optional
    /// `RVISOR_RPC_URL=...` / `RVISOR_DATA_URL=...`) lines (stdout).
    pub fn print_ready_banner(&self) {
        if self.backend.is_sim() {
            eprintln!(
                "[rvisor local] SIMULATOR MODE: running in-process Issue #4 HTTP simulator (NOT a real warden or Linux guest)."
            );
            eprintln!(
                "[rvisor local] endpoint={} strict_g1={} state_dir={}",
                self.api_url,
                self.strict_g1,
                self.state_dir.display()
            );
        } else {
            eprintln!(
                "[rvisor local] started {} at {} (state_dir={})",
                self.backend.as_str(),
                self.api_url,
                self.state_dir.display()
            );
        }
        if let Some(ref rpc_url) = self.rpc_url {
            eprintln!("[rvisor local] RVRP v2 sandbox lifecycle endpoint at {rpc_url}");
        }
        if let Some(ref data_url) = self.data_url {
            eprintln!("[rvisor local] data service (RVDT v2) at {data_url}");
        }
        if let Some(ref data_socket) = self.data_socket {
            eprintln!(
                "[rvisor local] in-sandbox /run/rvisor/data socket at {}",
                data_socket.display()
            );
        }
        if let Some(ref data_worker_socket) = self.data_worker_socket {
            eprintln!(
                "[rvisor local] in-sandbox /run/rvisor/data relay socket at {}",
                data_worker_socket.display()
            );
        }
        if let Some(edge) = &self.edge {
            eprint!("[rvisor local] {}", edge.summary());
        }
        if let Some(vivid) = &self.vivid {
            eprintln!(
                "[rvisor local] vivid runtime enabled (mode=overlay, monitor={})",
                vivid.monitor_bin.display()
            );
        }
        if let Some(ref url) = self.exposed_without_auth {
            eprintln!(
                "[rvisor local] WARNING: API at {url} beyond loopback WITHOUT a key (--insecure-no-auth)"
            );
        }
        let mut lines = format!("RVISOR_API_URL={}\n", self.api_url);
        if let Some(ref rpc_url) = self.rpc_url {
            lines.push_str(&format!("RVISOR_RPC_URL={rpc_url}\n"));
        }
        if let Some(ref path) = self.api_key_file {
            lines.push_str(&format!("RVISOR_API_KEY_FILE={}\n", path.display()));
        }
        if let Some(ref data_url) = self.data_url {
            lines.push_str(&format!("RVISOR_DATA_URL={data_url}\n"));
        }
        if let Some(ref data_worker_socket) = self.data_worker_socket {
            lines.push_str(&format!(
                "RVISOR_DATA_WORKER_SOCKET={}\n",
                data_worker_socket.display()
            ));
        }
        if let Some(ref guest) = self.guest {
            lines.push_str(&guest.env_lines());
        }
        if let Some(ref shell) = self.shell_guest {
            lines.push_str(&shell.env_lines());
        }
        if let Some(ref vivid) = self.vivid {
            lines.push_str(&vivid.env_lines());
        }
        // A reader that stops after the line it wanted must not take the stack down (EPIPE).
        let mut stdout = io::stdout().lock();
        let _ = stdout
            .write_all(lines.as_bytes())
            .and_then(|()| stdout.flush());
    }

    /// Block until a termination signal (`SIGTERM`/`SIGINT`), an unexpected child exit,
    /// or (if `exit_on_stdin_eof` is set) stdin closes.
    pub fn wait_foreground(&mut self, exit_on_stdin_eof: bool) -> Result<(), String> {
        let shutdown = install_termination_flag();
        self.wait_foreground_until(exit_on_stdin_eof, &shutdown)
    }

    /// Block until `shutdown` becomes `true`, a critical child exits unexpectedly,
    /// or (if `exit_on_stdin_eof` is set) stdin closes.
    pub fn wait_foreground_until(
        &mut self,
        exit_on_stdin_eof: bool,
        shutdown: &AtomicBool,
    ) -> Result<(), String> {
        let stdin_closed = Arc::new(AtomicBool::new(false));
        if exit_on_stdin_eof {
            let flag = Arc::clone(&stdin_closed);
            thread::spawn(move || {
                let mut stdin = io::stdin();
                let mut buf = [0u8; 64];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            flag.store(true, Ordering::Release);
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            });
        }

        loop {
            if shutdown.load(Ordering::Acquire) {
                return Ok(());
            }
            if exit_on_stdin_eof && stdin_closed.load(Ordering::Acquire) {
                return Ok(());
            }
            for child in &mut self.children {
                if let Ok(Some(status)) = child.try_wait() {
                    if shutdown.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    let stderr = child.stderr_snapshot();
                    let detail = stderr.trim();
                    return Err(format!(
                        "local stack process `{}` exited unexpectedly with {status}{}",
                        child.label(),
                        if detail.is_empty() {
                            String::new()
                        } else {
                            format!(": {detail}")
                        }
                    ));
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Shut down the stack. On Unix, explicit stop gives null workers a shared 500 ms
    /// grace period. Foreground `local up` calls stop after SIGTERM, SIGINT, configured
    /// stdin EOF, or an unexpected child exit. Plain drop kills children without that grace.
    pub fn stop(&mut self) {
        #[cfg(unix)]
        {
            use rustix::process::{Pid, Signal, kill_process};

            // Give all null workers the same step boundary while the scheduler is still alive.
            for child in self
                .children
                .iter_mut()
                .filter_map(ChildGuard::running_null_worker)
            {
                let _ = kill_process(Pid::from_child(child), Signal::TERM);
            }
            let deadline = Instant::now() + Duration::from_millis(500);
            while self
                .children
                .iter_mut()
                .any(|c| c.running_null_worker().is_some())
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
        }
        self.children.clear();
        self._pid_file_guard = None;
        self._data_bridge = None;
        self._data_worker_socket_guard = None;
        self._docker_cid = None;
        if let Some(mut sim) = self.sim.take() {
            sim.shutdown();
        }
    }

    fn start_sim(
        opts: &LocalUpOptions,
        state_dir: PathBuf,
        owned_temp_dir: Option<TempDirGuard>,
    ) -> Result<Self, String> {
        let sim = SimServer::start(SimConfig {
            bind_addr: SocketAddr::new(opts.bind_host, opts.port),
            strict_g1: opts.strict_g1,
            api_key: opts.api_key.clone(),
            state_dir: Some(state_dir.clone()),
            ..SimConfig::default()
        })
        .map_err(|e| {
            format!(
                "failed to start simulator on {}: {e}",
                SocketAddr::new(opts.bind_host, opts.port)
            )
        })?;

        let api_addr = client_addr_for_bind(sim.addr());
        let api_url = sim.api_url();
        Ok(Self {
            edge: None,
            api_addr,
            api_url,
            rpc_addr: None,
            rpc_url: None,
            data_addr: None,
            data_url: None,
            data_socket: None,
            data_worker_socket: None,
            guest: None,
            shell_guest: None,
            vivid: None,
            api_key_file: None,
            exposed_without_auth: None,
            backend: EffectiveBackend::Sim,
            strict_g1: opts.strict_g1,
            state_dir,
            children: Vec::new(),
            _pid_file_guard: None,
            _data_bridge: None,
            _data_worker_socket_guard: None,
            _docker_cid: None,
            sim: Some(sim),
            _owned_temp_dir: owned_temp_dir,
        })
    }

    fn start_real(
        opts: &LocalUpOptions,
        state_dir: PathBuf,
        owned_temp_dir: Option<TempDirGuard>,
        shutdown: Option<&AtomicBool>,
    ) -> Result<Self, String> {
        let parts = start_real_components(opts, &state_dir, shutdown)?;
        let rpc_url = parts.rpc_url();
        let data_url = parts.data_addr.map(|a| a.to_string());
        Ok(Self {
            edge: parts.edge,
            api_addr: parts.api_addr,
            api_url: format!("http://{}", parts.api_addr),
            rpc_addr: parts.rpc_addr,
            rpc_url,
            data_addr: parts.data_addr,
            data_url,
            data_socket: parts.data_socket,
            data_worker_socket: parts.data_worker_socket,
            guest: parts.guest,
            shell_guest: parts.shell_guest,
            vivid: parts.vivid,
            api_key_file: None,
            exposed_without_auth: None,
            backend: parts.backend,
            strict_g1: opts.strict_g1,
            state_dir,
            children: parts.children,
            _pid_file_guard: None,
            _data_bridge: parts.data_bridge,
            _data_worker_socket_guard: parts.data_worker_socket_guard,
            _docker_cid: parts.docker_cid,
            sim: None,
            _owned_temp_dir: owned_temp_dir,
        })
    }

    fn try_start_real_for_auto(
        opts: &LocalUpOptions,
        state_dir: &Path,
        shutdown: Option<&AtomicBool>,
    ) -> Result<RealParts, String> {
        if cfg!(target_os = "macos") && opts.bin_dir.is_none() {
            return Err(
                "macOS host requires `rvisor-dev:arm64` Docker container (--mode real)".into(),
            );
        }
        start_real_components(opts, state_dir, shutdown)
    }
}

struct RealParts {
    edge: Option<LocalEdge>,
    api_addr: SocketAddr,
    rpc_addr: Option<SocketAddr>,
    data_addr: Option<SocketAddr>,
    data_socket: Option<PathBuf>,
    data_worker_socket: Option<PathBuf>,
    data_bridge: Option<DataUnixBridge>,
    data_worker_socket_guard: Option<UnixSocketPathGuard>,
    backend: EffectiveBackend,
    children: Vec<ChildGuard>,
    docker_cid: Option<DockerCidGuard>,
    guest: Option<LocalGuest>,
    shell_guest: Option<LocalShellGuest>,
    vivid: Option<VividWorkerWiring>,
}

fn format_env_file(stack: &LocalStack, api_key: Option<&str>) -> String {
    let mut content = format!("RVISOR_API_URL={}\n", stack.api_url);
    if let Some(ref rpc_url) = stack.rpc_url {
        content.push_str(&format!("RVISOR_RPC_URL={rpc_url}\n"));
    }
    if let Some(ref path) = stack.api_key_file {
        content.push_str(&format!("RVISOR_API_KEY_FILE={}\n", path.display()));
    } else if let Some(key) = api_key {
        content.push_str(&format!("RVISOR_API_KEY={key}\n"));
    }
    if let Some(ref data_url) = stack.data_url {
        content.push_str(&format!("RVISOR_DATA_URL={data_url}\n"));
    }
    if let Some(ref data_worker_socket) = stack.data_worker_socket {
        content.push_str(&format!(
            "RVISOR_DATA_WORKER_SOCKET={}\n",
            data_worker_socket.display()
        ));
    }
    if let Some(ref edge) = stack.edge {
        content.push_str(&edge.env_lines());
    }
    if let Some(ref guest) = stack.guest {
        content.push_str(&guest.env_lines());
    }
    if let Some(ref shell) = stack.shell_guest {
        content.push_str(&shell.env_lines());
    }
    if let Some(ref vivid) = stack.vivid {
        content.push_str(&vivid.env_lines());
    }
    content
}

fn write_env_file(path: &Path, stack: &LocalStack, api_key: Option<&str>) -> Result<(), String> {
    write_file_atomic(path, &format_env_file(stack, api_key))
}

/// Safe upper bound for `sockaddr_un.sun_path` across macOS (104) and Linux (108).
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

/// RAII guard for a Unix socket path (and any fallback short temporary directory).
/// Unlinks the socket file on drop so killed child processes never leave stale sockets behind.
struct UnixSocketPathGuard {
    path: PathBuf,
    _owned_dir: Option<TempDirGuard>,
}

impl UnixSocketPathGuard {
    fn allocate(
        state_dir: &Path,
        filename: &str,
        fallback_prefix: &str,
        fallback_filename: &str,
    ) -> Result<Self, String> {
        let candidate = state_dir.join(filename);
        let (path, owned_dir) = if candidate.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            (candidate, None)
        } else {
            let guard = TempDirGuard::new(fallback_prefix).map_err(|e| {
                format!("failed to create short temp dir for Unix socket `{filename}`: {e}")
            })?;
            let path = guard.path().join(fallback_filename);
            (path, Some(guard))
        };
        Ok(Self {
            path,
            _owned_dir: owned_dir,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UnixSocketPathGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// In-process Unix domain socket -> loopback TCP bridge exposing the local `rvisor-infra-data`
/// TCP listener at a host Unix socket path for `rvisor-worker --data-socket <path>`.
///
/// Both host clients (`RVISOR_DATA_URL`, TCP) and sandboxes (`/run/rvisor/data` -> warden
/// `--data-socket`, Unix stream) speak plain byte-stream RVDT v2 to the exact same
/// `rvisor-infra-data` instance.
#[cfg(unix)]
type BridgePeer = (
    Arc<std::os::unix::net::UnixStream>,
    Arc<std::net::TcpStream>,
);

#[cfg(unix)]
type ActiveBridgePeers = Mutex<std::collections::HashMap<u64, BridgePeer>>;

#[cfg(unix)]
struct DataUnixBridge {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    active_peers: Arc<ActiveBridgePeers>,
    accept_thread: Option<thread::JoinHandle<()>>,
    _owned_sock_dir: Option<TempDirGuard>,
}

#[cfg(unix)]
impl DataUnixBridge {
    fn start(state_dir: &Path, upstream_addr: SocketAddr) -> Result<Self, String> {
        use std::collections::HashMap;
        use std::net::{Shutdown, TcpStream};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let candidate = state_dir.join("data.sock");
        let (socket_path, owned_sock_dir) =
            if candidate.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
                (candidate, None)
            } else {
                let guard = TempDirGuard::new("rv-ds").map_err(|e| {
                    format!("failed to create short temp dir for data Unix socket: {e}")
                })?;
                let path = guard.path().join("d.sock");
                (path, Some(guard))
            };

        if socket_path.exists() {
            let _ = fs::remove_file(&socket_path);
        }
        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            format!(
                "failed to bind data Unix socket `{}`: {e}",
                socket_path.display()
            )
        })?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).map_err(|e| {
            let _ = fs::remove_file(&socket_path);
            format!(
                "failed to chmod 0600 data Unix socket `{}`: {e}",
                socket_path.display()
            )
        })?;

        let stop = Arc::new(AtomicBool::new(false));
        let active_peers: Arc<ActiveBridgePeers> = Arc::new(Mutex::new(HashMap::new()));
        let next_conn_id = Arc::new(AtomicU64::new(1));

        let stop_bg = Arc::clone(&stop);
        let peers_bg = Arc::clone(&active_peers);
        let accept_thread = thread::Builder::new()
            .name("rvisor-local-data-bridge".to_owned())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(unix_stream) = incoming else {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
                    let peers = Arc::clone(&peers_bg);
                    let stop_conn = Arc::clone(&stop_bg);
                    let _ = thread::Builder::new()
                        .name(format!("rvisor-data-conn-{conn_id}"))
                        .spawn(move || {
                            if stop_conn.load(Ordering::Acquire) {
                                return;
                            }
                            let Ok(tcp_stream) =
                                TcpStream::connect_timeout(&upstream_addr, Duration::from_secs(5))
                            else {
                                return;
                            };
                            let _ = tcp_stream.set_nodelay(true);

                            let unix = Arc::new(unix_stream);
                            let tcp = Arc::new(tcp_stream);

                            if let Ok(mut map) = peers.lock() {
                                if stop_conn.load(Ordering::Acquire) {
                                    return;
                                }
                                map.insert(conn_id, (Arc::clone(&unix), Arc::clone(&tcp)));
                            }

                            struct PeerRemoveGuard<'a> {
                                id: u64,
                                peers: &'a ActiveBridgePeers,
                            }
                            impl Drop for PeerRemoveGuard<'_> {
                                fn drop(&mut self) {
                                    if let Ok(mut map) = self.peers.lock() {
                                        map.remove(&self.id);
                                    }
                                }
                            }
                            let _remove_guard = PeerRemoveGuard {
                                id: conn_id,
                                peers: &peers,
                            };

                            thread::scope(|s| {
                                let u_ref = &*unix;
                                let t_ref = &*tcp;
                                let u2t = s.spawn(move || {
                                    let mut r = u_ref;
                                    let mut w = t_ref;
                                    let _ = io::copy(&mut r, &mut w);
                                    let _ = t_ref.shutdown(Shutdown::Write);
                                });
                                let mut r = t_ref;
                                let mut w = u_ref;
                                let _ = io::copy(&mut r, &mut w);
                                let _ = u_ref.shutdown(Shutdown::Write);
                                let _ = u2t.join();
                            });
                            let _ = unix.shutdown(Shutdown::Both);
                            let _ = tcp.shutdown(Shutdown::Both);
                        });
                }
            })
            .map_err(|e| {
                let _ = fs::remove_file(&socket_path);
                format!("failed to spawn data Unix bridge thread: {e}")
            })?;

        Ok(Self {
            socket_path,
            stop,
            active_peers,
            accept_thread: Some(accept_thread),
            _owned_sock_dir: owned_sock_dir,
        })
    }

    fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

#[cfg(unix)]
impl Drop for DataUnixBridge {
    fn drop(&mut self) {
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;

        self.stop.store(true, Ordering::Release);
        // Wake blocking UnixListener::accept() immediately with a dummy connect.
        let _ = UnixStream::connect(&self.socket_path);
        if let Ok(mut map) = self.active_peers.lock() {
            for (_, (u, t)) in map.drain() {
                let _ = u.shutdown(Shutdown::Both);
                let _ = t.shutdown(Shutdown::Both);
            }
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

#[cfg(not(unix))]
struct DataUnixBridge;

#[cfg(not(unix))]
impl DataUnixBridge {
    fn start(_state_dir: &Path, _upstream_addr: SocketAddr) -> Result<Self, String> {
        Err("Unix domain sockets are unsupported on this platform".to_owned())
    }

    fn socket_path(&self) -> &Path {
        Path::new("")
    }
}

/// Guest fixture seeded as a cold-boot spec into the local worker's blob dir.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalGuest {
    pub name: String,
    pub spec_digest: Digest,
    pub image_digest: Digest,
}

impl LocalGuest {
    fn env_lines(&self) -> String {
        format!(
            "RVISOR_SPEC_DIGEST={}\nRVISOR_IMAGE_DIGEST={}\n",
            hex_encode(&self.spec_digest),
            hex_encode(&self.image_digest)
        )
    }
}

/// Ubuntu root filesystem imported into the local worker's blob dir for `rvisor shell`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalShellGuest {
    pub spec_digest: Digest,
    /// Tagged 33-byte (`66`-hex-digit) RVIM image blob id (`rvisor-image` / API `--image-alias`).
    pub image_id: [u8; 33],
}

impl LocalShellGuest {
    fn env_lines(&self) -> String {
        format!(
            "RVISOR_SHELL_SPEC_DIGEST={}\nRVISOR_UBUNTU_IMAGE_ID={}\n",
            hex_encode(&self.spec_digest),
            hex_encode(&self.image_id)
        )
    }
}

/// Format an endpoint URL as a client elsewhere sees it: an unspecified bind stays unspecified,
/// so a remote client must name the address it reaches instead of dialing its own loopback.
fn client_endpoint_url(scheme: &str, bind_host: IpAddr, addr: SocketAddr) -> String {
    if bind_host.is_unspecified() {
        format!("{scheme}://{}", SocketAddr::new(bind_host, addr.port()))
    } else {
        format!("{scheme}://{addr}")
    }
}

/// The API's URL as a client elsewhere sees it: an unspecified bind stays unspecified, so a
/// client must name the address it reaches instead of dialing its own loopback.
fn client_api_url(bind_host: IpAddr, api_addr: SocketAddr) -> String {
    client_endpoint_url("http", bind_host, api_addr)
}

/// The RVRP endpoint URL as a client elsewhere sees it: an unspecified bind stays unspecified,
/// so a client must name the address it reaches instead of dialing its own loopback.
fn client_rpc_url(bind_host: IpAddr, rpc_addr: SocketAddr) -> String {
    client_endpoint_url("rvrp", bind_host, rpc_addr)
}

/// Write `path` (mode 0600) with a fresh random key unless it already exists.
pub fn create_api_key_file_if_missing(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if path.exists() {
        if fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            eprintln!(
                "[rvisor local] WARNING: API key file {} is readable by other users; `chmod 600` it",
                path.display()
            );
        }
        return Ok(());
    }
    let fail = |e: io::Error| format!("cannot create API key file `{}`: {e}", path.display());
    let mut raw = [0u8; 24];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .map_err(fail)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| writeln!(f, "rvk_{}", hex_encode(&raw)))
        .map_err(fail)?;
    eprintln!("[rvisor local] wrote a new API key to {}", path.display());
    Ok(())
}

/// Generate a fresh 32-byte random key (64 hex chars, mode 0600).
fn write_ephemeral_key_file(path: &Path) -> Result<(), String> {
    let mut raw = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .map_err(|e| format!("failed to generate ephemeral key: {e}"))?;
    write_file_atomic(path, &format!("{}\n", hex_encode(&raw)))
}

/// Fixture booted by `--worker real` creates (built by `cargo xtask fixtures`).
pub const DEFAULT_GUEST: &str = "spinloop";

#[cfg(target_arch = "aarch64")]
const FIXTURE_ARCH: (&str, &str) = ("RVISOR_FIXTURES_DIR", "aarch64-linux-musl");
#[cfg(not(target_arch = "aarch64"))]
const FIXTURE_ARCH: (&str, &str) = ("RVISOR_X86_64_FIXTURES_DIR", "x86_64-linux-musl");

fn find_fixtures_dir(explicit: Option<&Path>, worker_bin: &Path) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        return Ok(dir.to_path_buf());
    }
    let (env_var, subdir) = FIXTURE_ARCH;
    let candidates = env::var_os(env_var)
        .map(PathBuf::from)
        .into_iter()
        // `<target>/<profile>/rvisor-worker` -> `<target>/fixtures/<arch>`.
        .chain(
            worker_bin
                .parent()
                .and_then(Path::parent)
                .map(|t| t.join("fixtures").join(subdir)),
        )
        .chain(find_workspace_root().map(|r| r.join("target").join("fixtures").join(subdir)));
    let mut tried = Vec::new();
    for dir in candidates {
        if dir.join(DEFAULT_GUEST).is_file() {
            return Ok(dir);
        }
        tried.push(dir.display().to_string());
    }
    Err(format!(
        "missing musl gate fixture `{DEFAULT_GUEST}` (run `cargo xtask fixtures` or pass `--fixtures-dir`; tried {})",
        tried.join(", ")
    ))
}

/// Store every fixture in `fixtures_dir` plus its `ColdBootSpec` into `blob_dir`.
fn seed_fixture_blobs(blob_dir: &Path, fixtures_dir: &Path) -> Result<LocalGuest, String> {
    let store = LocalDirStore::open(blob_dir)
        .map_err(|e| format!("failed to open blob dir `{}`: {e}", blob_dir.display()))?;
    let mut paths: Vec<PathBuf> = fs::read_dir(fixtures_dir)
        .map_err(|e| format!("failed to read `{}`: {e}", fixtures_dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    paths.sort();
    let mut default = None;
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let bytes =
            fs::read(&path).map_err(|e| format!("failed to read `{}`: {e}", path.display()))?;
        let (image, _) = store
            .put_data(&bytes)
            .map_err(|e| format!("failed to store `{name}`: {e}"))?;
        let spec = ColdBootSpec {
            image,
            argv: vec![name.clone()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        };
        let (spec_id, _) = store
            .put_cold_boot_spec(&spec)
            .map_err(|e| format!("failed to store `{name}` cold-boot spec: {e}"))?;
        let guest = LocalGuest {
            name,
            spec_digest: spec_id.digest,
            image_digest: image.digest,
        };
        eprintln!(
            "[rvisor local] seeded guest `{}` spec_digest={} image_digest={}",
            guest.name,
            hex_encode(&guest.spec_digest),
            hex_encode(&guest.image_digest)
        );
        if guest.name == DEFAULT_GUEST {
            default = Some(guest);
        }
    }
    default.ok_or_else(|| {
        format!(
            "fixture `{DEFAULT_GUEST}` missing from `{}`",
            fixtures_dir.display()
        )
    })
}

const UBUNTU_TARBALL_NAME: &str = "ubuntu-base.tar.gz";

#[cfg(target_arch = "aarch64")]
const UBUNTU_FIXTURE_SUBDIR: &str = "aarch64-linux-gnu";
#[cfg(not(target_arch = "aarch64"))]
const UBUNTU_FIXTURE_SUBDIR: &str = "x86_64-linux-gnu";

#[cfg(target_arch = "aarch64")]
const VIVID_FIXTURE_SUBDIR: &str = "arm64-vivid";
#[cfg(not(target_arch = "aarch64"))]
const VIVID_FIXTURE_SUBDIR: &str = "x86_64-vivid";

#[cfg(target_arch = "aarch64")]
const VIVID_KERNEL_NAME: &str = "Image";
#[cfg(not(target_arch = "aarch64"))]
const VIVID_KERNEL_NAME: &str = "vmlinux";

/// Resolved Vivid monitor binary, guest kernel, and overlay image wiring for `rvisor-worker`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VividWorkerWiring {
    pub monitor_bin: PathBuf,
    pub kernel: PathBuf,
    pub cache_dir: PathBuf,
    pub initrd: PathBuf,
    pub upper_mib: Option<u64>,
}

impl VividWorkerWiring {
    pub fn env_lines(&self) -> String {
        "RVISOR_VIVID_ENABLED=1\nRVISOR_VIVID_MODE=overlay\n".to_owned()
    }

    /// Append `--vivid-*` arguments for this wiring onto a `rvisor-worker` command.
    ///
    /// Uses overlay image mode (`--vivid-cache-dir` + `--vivid-initrd`, never `--root-disk`,
    /// which `rvisor-worker` rejects because multiple jobs would share one writable disk).
    pub fn apply_worker_args(&self, cmd: &mut Command) {
        cmd.arg("--vivid-monitor-bin")
            .arg(&self.monitor_bin)
            .arg("--vivid-cache-dir")
            .arg(&self.cache_dir)
            .arg("--vivid-initrd")
            .arg(&self.initrd)
            .arg(format!(
                "--vivid-monitor-arg=--kernel={}",
                self.kernel.display()
            ));
        if let Some(mib) = self.upper_mib {
            cmd.arg("--vivid-upper-mib").arg(mib.to_string());
        }
    }
}

fn find_vivid_fixture_dir(
    explicit: Option<&Path>,
    fixtures_dir: Option<&Path>,
    worker_bin: &Path,
) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        if dir.is_dir() {
            return Ok(dir.to_path_buf());
        }
        return Err(format!(
            "Vivid fixture directory `{}` does not exist or is not a directory (run `cargo xtask fixtures --vivid --vivid-initrd --vivid-agent built`)",
            dir.display()
        ));
    }
    let candidates = env::var_os("RVISOR_VIVID_FIXTURE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain(
            fixtures_dir
                .and_then(Path::parent)
                .map(|p| p.join(VIVID_FIXTURE_SUBDIR)),
        )
        .chain(fixtures_dir.map(|d| d.join(VIVID_FIXTURE_SUBDIR)))
        .chain(
            worker_bin
                .parent()
                .and_then(Path::parent)
                .map(|t| t.join("fixtures").join(VIVID_FIXTURE_SUBDIR)),
        )
        .chain(
            find_workspace_root()
                .map(|r| r.join("target").join("fixtures").join(VIVID_FIXTURE_SUBDIR)),
        );
    let mut tried = Vec::new();
    for dir in candidates {
        if dir.join(VIVID_KERNEL_NAME).is_file() {
            return Ok(dir);
        }
        tried.push(dir.display().to_string());
    }
    Err(format!(
        "missing Vivid fixture directory (run `cargo xtask fixtures --vivid --vivid-initrd --vivid-agent built` or pass `--vivid-fixture <dir>`; tried {})",
        tried.join(", ")
    ))
}

/// Resolve `rvisor-vivid-monitor` and Vivid guest fixtures into [`VividWorkerWiring`].
pub fn resolve_vivid_wiring(
    opts: &LocalUpOptions,
    worker_bin: &Path,
    state_dir: &Path,
) -> Result<VividWorkerWiring, String> {
    if let Some(mib) = opts.vivid_upper_mib {
        LocalUpOptions::validate_vivid_upper_mib(mib)?;
    }
    let monitor_bin = match &opts.vivid_monitor_bin {
        Some(path) => {
            if !path.is_file() {
                return Err(format!(
                    "missing `rvisor-vivid-monitor` binary at `{}` (build `cargo build -p rvisor-vivid --bin rvisor-vivid-monitor`)",
                    path.display()
                ));
            }
            path.clone()
        }
        None => find_binary("rvisor-vivid-monitor", opts.bin_dir.as_deref()).ok_or_else(|| {
            "missing `rvisor-vivid-monitor` binary (build `cargo build -p rvisor-vivid --bin rvisor-vivid-monitor`)"
                .to_owned()
        })?,
    };

    let fixture_dir = find_vivid_fixture_dir(
        opts.vivid_fixture.as_deref(),
        opts.fixtures_dir.as_deref(),
        worker_bin,
    )?;

    let kernel = fixture_dir.join(VIVID_KERNEL_NAME);
    if !kernel.is_file() {
        return Err(format!(
            "missing Vivid kernel `{VIVID_KERNEL_NAME}` in `{}` (run `cargo xtask fixtures --vivid --vivid-initrd --vivid-agent built`)",
            fixture_dir.display()
        ));
    }

    let initrd = fixture_dir.join("initrd.cpio");
    if !initrd.is_file() {
        return Err(format!(
            "missing Vivid initrd `initrd.cpio` in `{}` (run `cargo xtask fixtures --vivid --vivid-initrd --vivid-agent built`)",
            fixture_dir.display()
        ));
    }
    let cache_dir = state_dir.join("vivid-cache");
    fs::create_dir_all(&cache_dir).map_err(|e| {
        format!(
            "failed to create Vivid cache directory `{}`: {e}",
            cache_dir.display()
        )
    })?;

    Ok(VividWorkerWiring {
        monitor_bin,
        kernel,
        cache_dir,
        initrd,
        upper_mib: opts.vivid_upper_mib,
    })
}

fn find_ubuntu_tarball(explicit: Option<&Path>, worker_bin: &Path) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "Ubuntu rootfs tarball `{}` does not exist or is not a file",
            path.display()
        ));
    }
    let candidates = env::var_os("RVISOR_UBUNTU_FIXTURE_DIR")
        .map(|d| PathBuf::from(d).join(UBUNTU_TARBALL_NAME))
        .into_iter()
        .chain(worker_bin.parent().and_then(Path::parent).map(|t| {
            t.join("fixtures")
                .join(UBUNTU_FIXTURE_SUBDIR)
                .join(UBUNTU_TARBALL_NAME)
        }))
        .chain(find_workspace_root().map(|r| {
            r.join("target")
                .join("fixtures")
                .join(UBUNTU_FIXTURE_SUBDIR)
                .join(UBUNTU_TARBALL_NAME)
        }));
    let mut tried = Vec::new();
    for path in candidates {
        if path.is_file() {
            return Ok(path);
        }
        tried.push(path.display().to_string());
    }
    Err(format!(
        "missing Ubuntu fixture tarball `{UBUNTU_TARBALL_NAME}` (run `cargo xtask fixtures --ubuntu` or pass `--ubuntu-tarball <path>`; tried {})",
        tried.join(", ")
    ))
}

/// Import an Ubuntu rootfs tarball into `blob_dir` via `rvisor-image` and store a `/bin/bash`
/// `ColdBootSpec` for `rvisor shell`.
pub fn seed_ubuntu_shell_blob(
    blob_dir: &Path,
    tarball_path: &Path,
) -> Result<LocalShellGuest, String> {
    let store = LocalDirStore::open(blob_dir)
        .map_err(|e| format!("failed to open blob dir `{}`: {e}", blob_dir.display()))?;
    let file = fs::File::open(tarball_path)
        .map_err(|e| format!("failed to open `{}`: {e}", tarball_path.display()))?;
    let default_env = vec![
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
        "TERM=xterm-256color".to_owned(),
        "HOME=/root".to_owned(),
    ];
    let config = ImageConfig {
        entrypoint: Vec::new(),
        cmd: vec!["/bin/bash".to_owned()],
        env: default_env.clone(),
        working_dir: "/root".to_owned(),
        user: String::new(),
    };
    let ingested = ingest_rootfs_tar(&store, file, config, &IngestOptions::default())
        .map_err(|e| format!("failed to import `{}`: {e}", tarball_path.display()))?;
    let spec = ColdBootSpec {
        image: ingested.image_id,
        argv: vec!["/bin/bash".to_owned()],
        env: default_env,
        tty: true,
        options: Default::default(),
    };
    let (spec_id, _) = store
        .put_cold_boot_spec(&spec)
        .map_err(|e| format!("failed to store ubuntu shell cold-boot spec: {e}"))?;
    let shell_guest = LocalShellGuest {
        spec_digest: spec_id.digest,
        image_id: ingested.image_id.to_bytes(),
    };
    eprintln!(
        "[rvisor local] seeded ubuntu shell spec_digest={} image_id={}",
        hex_encode(&shell_guest.spec_digest),
        hex_encode(&shell_guest.image_id)
    );
    Ok(shell_guest)
}

/// Build the `rvisor-infra-scheduler` command. Both `WorkerKind::Warden` (`rvisor-worker`) and
/// `WorkerKind::Null` (`rvisor-bench null-worker`) renew their leases automatically (#432, #914),
/// so `--lease-duration-ms` is omitted and the scheduler uses its real default lease duration.
fn build_scheduler_command(
    sched_bin: &Path,
    sched_state: &Path,
    sched_addr_file: &Path,
    tunnel_key: Option<&Path>,
) -> Command {
    let mut cmd = Command::new(sched_bin);
    cmd.arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--state-dir")
        .arg(sched_state)
        .arg("--addr-file")
        .arg(sched_addr_file);
    if let Some(key) = tunnel_key {
        cmd.arg("--tunnel-key-file").arg(key);
    }
    cmd
}

/// Build the `rvisor-infra-api` command for `--mode real`.
///
/// When a real worker blob store is initialized, passes `--blob-dir` so inline-spec creates
/// (`rvisor shell --image <alias|id>`) work out of the box, and when `--shell` seeded the
/// Ubuntu rootfs, registers `--image-alias ubuntu=<image_id>`.
#[allow(clippy::too_many_arguments)]
fn build_api_command(
    api_bin: &Path,
    sched_addr: SocketAddr,
    api_state: &Path,
    api_addr_file: &Path,
    peer_key_file: Option<&Path>,
    blob_dir: Option<&Path>,
    shell_guest: Option<&LocalShellGuest>,
    opts: &LocalUpOptions,
) -> Command {
    let mut api_cmd = Command::new(api_bin);
    api_cmd
        .arg("--listen")
        .arg(SocketAddr::new(opts.bind_host, opts.port).to_string())
        .arg("--scheduler")
        .arg(sched_addr.to_string())
        .arg("--state-dir")
        .arg(api_state)
        .arg("--addr-file")
        .arg(api_addr_file)
        .arg("--rpc-listen")
        .arg(SocketAddr::new(opts.bind_host, 0).to_string());
    api_cmd.env_remove("RVISOR_API_KEY");
    if let Some(peer_key) = peer_key_file {
        api_cmd.arg("--peer-key-file").arg(peer_key);
    }
    if let Some(blob_dir) = blob_dir {
        api_cmd.arg("--blob-dir").arg(blob_dir);
        if let Some(shell) = shell_guest {
            api_cmd
                .arg("--image-alias")
                .arg(format!("ubuntu={}", hex_encode(&shell.image_id)));
        }
    }
    if let Some(ref path) = opts.api_key_file {
        api_cmd
            .arg("--api-key-file")
            .arg(fs::canonicalize(path).unwrap_or_else(|_| path.clone()));
    } else if let Some(ref key) = opts.api_key {
        api_cmd.env("RVISOR_API_KEY", key);
    } else if !opts.bind_host.is_loopback() {
        api_cmd.arg("--allow-unauthenticated");
    }
    api_cmd
}

/// Data endpoint flag passed to `rvisor-worker` for in-sandbox `/run/rvisor/data`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WorkerDataSocket<'a> {
    /// Direct bridged `rvisor-infra-data` Unix socket (`--data-socket <path>`).
    Direct(&'a Path),
    /// Local `rvisor-worker --personality data` relay socket (`--data-worker-socket <path>`).
    Relay(&'a Path),
}

/// Build the `rvisor-worker --personality data` relay command pointing upstream at `data_addr`.
pub fn build_data_relay_command(
    worker_bin: &Path,
    socket_path: &Path,
    data_addr: SocketAddr,
) -> Command {
    let mut cmd = Command::new(worker_bin);
    cmd.arg("--personality")
        .arg("data")
        .arg("--listen")
        .arg(format!("unix://{}", socket_path.display()))
        .arg("--data-addr")
        .arg(data_addr.to_string());
    cmd
}

/// Build the `rvisor-worker` command for `--worker real` (`WorkerKind::Warden`).
///
/// By default (`opts.net == true`), passes `--net` and `--egress-uplink host` (or `none` if
/// overridden), plus any `--net-tenant`, `--net-egress-block`, `--egress-uplink-allow`, and
/// `--egress-uplink-deny` flags. When `data_socket` is `Some`, passes either `--data-socket <path>`
/// (`WorkerDataSocket::Direct`) or `--data-worker-socket <path>` (`WorkerDataSocket::Relay`)
/// so spawned sandboxes receive `/run/rvisor/data`.
#[allow(clippy::too_many_arguments)]
pub fn build_worker_command(
    worker_bin: &Path,
    warden_bin: &Path,
    sched_addr: SocketAddr,
    blob_dir: &Path,
    journal_dir: &Path,
    peer_key_file: Option<&Path>,
    data_socket: Option<WorkerDataSocket<'_>>,
    vivid: Option<&VividWorkerWiring>,
    identity: Option<&str>,
    opts: &LocalUpOptions,
) -> Command {
    let mut cmd = Command::new(worker_bin);
    cmd.arg("--control-plane")
        .arg(sched_addr.to_string())
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--blob-dir")
        .arg(blob_dir)
        .arg("--journal-dir")
        .arg(journal_dir)
        .arg("--warden-bin")
        .arg(warden_bin);
    if let Some(id) = identity {
        cmd.arg("--identity").arg(id);
    }
    if let Some(peer_key) = peer_key_file {
        cmd.arg("--peer-key-file").arg(peer_key);
    }
    match data_socket {
        Some(WorkerDataSocket::Direct(sock)) => {
            cmd.arg("--data-socket").arg(sock);
        }
        Some(WorkerDataSocket::Relay(sock)) => {
            cmd.arg("--data-worker-socket").arg(sock);
        }
        None => {}
    }
    if let Some(vivid) = vivid {
        vivid.apply_worker_args(&mut cmd);
    }
    if let Some(uplink) = opts.effective_egress_uplink() {
        cmd.arg("--net").arg("--egress-uplink").arg(uplink.as_str());
        if let Some(tenant) = opts.net_tenant {
            cmd.arg("--net-tenant").arg(tenant.to_string());
        }
        for block in &opts.net_egress_blocks {
            cmd.arg("--net-egress-block").arg(block);
        }
        if uplink == EgressUplinkMode::Host {
            for cidr in &opts.egress_uplink_allow {
                cmd.arg("--egress-uplink-allow").arg(cidr);
            }
            for cidr in &opts.egress_uplink_deny {
                cmd.arg("--egress-uplink-deny").arg(cidr);
            }
        }
    }
    cmd
}

fn add_worker_edge(cmd: &mut Command, tunnel: SocketAddr) {
    cmd.args(["--net-tunnel-bind", "127.0.0.1:0", "--net-edge"])
        .arg(tunnel.to_string());
}

impl RealParts {
    fn rpc_url(&self) -> Option<String> {
        self.rpc_addr.map(|a| format!("rvrp://{a}"))
    }
}

struct LocalEdge {
    listen: SocketAddr,
    tunnel: SocketAddr,
    service_id: String,
    device: String,
}

impl LocalEdge {
    fn summary(&self) -> String {
        format!(
            "edge listen={} service_id={} tun={}\n",
            self.listen, self.service_id, self.device
        )
    }

    fn env_lines(&self) -> String {
        format!(
            "RVISOR_EDGE_URL=http://{}\nRVISOR_EDGE_SERVICE_ID={}\nRVISOR_EDGE_TUN={}\n",
            self.listen, self.service_id, self.device
        )
    }
}

fn check_edge_capability(status: &str) -> Result<(), String> {
    let effective = status
        .lines()
        .find_map(|line| u64::from_str_radix(line.strip_prefix("CapEff:")?.trim(), 16).ok())
        .unwrap_or(0);
    if effective & (1 << 12) == 0 {
        return Err("`--edge` requires Linux CAP_NET_ADMIN; run as root or inside unshare -Urn with loopback up".into());
    }
    Ok(())
}

fn edge_start_tick(shutdown: Option<&AtomicBool>, deadline: Instant) -> Result<(), String> {
    if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
        return Err("interrupted by shutdown signal while starting `rvisor-infra-edge`".into());
    }
    if Instant::now() >= deadline {
        return Err("timed out starting `rvisor-infra-edge`".into());
    }
    thread::sleep(Duration::from_millis(10));
    Ok(())
}

fn issue_edge_token(
    api: SocketAddr,
    admin: &str,
    service: &str,
    tenant: u64,
    shutdown: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<String, String> {
    if admin.bytes().any(|b| b.is_ascii_control()) {
        return Err("invalid API credential".into());
    }
    let body = format!(r#"{{"tenant_id":{tenant}}}"#);
    let request = format!(
        "POST /v1/internal/services/{service}/router-tokens HTTP/1.1\r\nHost: {api}\r\nAuthorization: Bearer {admin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1));
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let exchange = || -> io::Result<String> {
            let mut stream = TcpStream::connect_timeout(&api, timeout)?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            stream.write_all(request.as_bytes())?;
            let mut reply = String::new();
            stream.take(65536).read_to_string(&mut reply)?;
            Ok(reply)
        };
        let _ = tx.send(exchange());
    });
    loop {
        if let Ok(reply) = rx.try_recv() {
            return parse_edge_token(
                &reply.map_err(|e| format!("request scoped edge credential: {e}"))?,
            );
        }
        edge_start_tick(shutdown, deadline)?;
    }
}

fn parse_edge_token(reply: &str) -> Result<String, String> {
    let (headers, body) = reply
        .split_once("\r\n\r\n")
        .ok_or("invalid router token response")?;
    let code = headers
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok());
    if code != Some(201) {
        return Err(format!(
            "request scoped edge credential: HTTP {}",
            code.unwrap_or(0)
        ));
    }
    rvisor_sdk::parse_json(body)
        .ok()
        .and_then(|v| v.get("token")?.as_str().map(String::from))
        .filter(|token| {
            token.starts_with("rvrt_")
                && !token
                    .bytes()
                    .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        })
        .ok_or_else(|| "missing scoped credential in router token response".into())
}

fn build_edge_command(
    bin: &Path,
    api: SocketAddr,
    service: &str,
    tenant: u64,
    key: &Path,
    credential: &Path,
    ingress: Ipv6Addr,
) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args(["service-router", "--api"])
        .arg(api.to_string())
        .args(["--api-host-check", "--service-id", service, "--tenant-id"])
        .arg(tenant.to_string())
        .args([
            "--listen",
            "127.0.0.1:0",
            "--tun",
            "rvedge%d",
            "--tunnel-bind",
            "127.0.0.1:0",
            "--tunnel-key-file",
        ])
        .arg(key)
        .args(["--region", "0", "--edge-ingress-addr"])
        .arg(ingress.to_string())
        .arg("--api-token-file")
        .arg(credential)
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_API_KEY_FILE")
        .env_remove("RVISOR_ROUTER_TOKEN");
    cmd
}

fn start_edge(
    opts: &LocalUpOptions,
    state_dir: &Path,
    api: SocketAddr,
    scheduler_port: u16,
    secrets: &Path,
    shutdown: Option<&AtomicBool>,
) -> Result<(LocalEdge, ChildGuard), String> {
    let bin = find_binary("rvisor-infra-edge", opts.bin_dir.as_deref())
        .ok_or("missing `rvisor-infra-edge` binary")?;
    let service = opts.edge_service_id.as_deref().unwrap_or("default");
    let tenant = opts.net_tenant.unwrap_or(1);
    let admin = opts
        .api_key
        .as_deref()
        .ok_or("missing admin key for router token issuance")?;
    let deadline = Instant::now() + opts.startup_timeout;
    let token = issue_edge_token(api, admin, service, tenant, shutdown, deadline)?;
    let credential = secrets.join("edge.token");
    write_file_atomic(&credential, &token)?;
    let ingress = Ipv6Addr::new(0xfd00, 0x7276, 3, 0, 0, 0, 0, scheduler_port);
    let mut cmd = build_edge_command(
        &bin,
        api,
        service,
        tenant,
        &secrets.join("tunnel.key"),
        &credential,
        ingress,
    );
    let mut child = ChildGuard::spawn(
        &mut cmd,
        "rvisor-infra-edge",
        Some(opts.log_dir.as_deref().unwrap_or(state_dir)),
    )?;
    loop {
        let stdout = child.stdout_snapshot();
        if let Some(line) = stdout
            .split_inclusive('\n')
            .find(|l| l.starts_with("rvisor-infra-edge service-router ready ") && l.ends_with('\n'))
        {
            let field = |prefix| {
                line.split_whitespace()
                    .find_map(|s| s.strip_prefix(prefix))
                    .ok_or("incomplete edge ready line")
            };
            let edge = LocalEdge {
                listen: field("listen=")?
                    .parse()
                    .map_err(|_| "invalid edge listen address")?,
                tunnel: field("tunnel=")?
                    .parse()
                    .map_err(|_| "invalid edge tunnel address")?,
                service_id: field("service_id=")?.to_owned(),
                device: field("tun=")?.to_owned(),
            };
            fs::remove_file(&credential)
                .map_err(|e| format!("remove edge credential file: {e}"))?;
            let mut route = ChildGuard::spawn(
                Command::new("ip").args([
                    "-6",
                    "route",
                    "add",
                    "fd00:7276::/48",
                    "dev",
                    &edge.device,
                    "src",
                    &ingress.to_string(),
                ]),
                "ip",
                None,
            )?;
            let added = loop {
                if let Some(status) = route.try_wait().map_err(|e| e.to_string())? {
                    break status;
                }
                edge_start_tick(shutdown, deadline)?;
            };
            if !added.success() {
                return Err(format!(
                    "add sandbox route: {}",
                    route.stderr_snapshot().trim()
                ));
            }
            return Ok((edge, child));
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Err(format!(
                "edge exited before ready ({status}): {}",
                child.stderr_snapshot().trim()
            ));
        }
        edge_start_tick(shutdown, deadline)?;
    }
}

fn start_real_components(
    opts: &LocalUpOptions,
    state_dir: &Path,
    shutdown: Option<&AtomicBool>,
) -> Result<RealParts, String> {
    // On macOS (unless an explicit --bin-dir was provided for testing), delegate real mode
    // into the `rvisor-dev:arm64` Linux container.
    let want_shell = opts.shell || opts.ubuntu_tarball.is_some();
    if cfg!(target_os = "macos") && opts.bin_dir.is_none() {
        if want_shell {
            return Err(
                "`--shell` / `--ubuntu-tarball` is not supported via macOS Docker delegation; run `rvisor local up --shell` on Linux (or `--mode sim`)"
                    .to_owned(),
            );
        }
        if !opts.bind_host.is_loopback() || opts.api_key.is_some() {
            return Err(
                "the macOS Docker stack serves the host's loopback without a key; --listen beyond loopback and API keys need a Linux stack machine"
                    .to_owned(),
            );
        }
        let workspace_root = find_workspace_root().ok_or_else(|| {
            "could not locate rvisor workspace root for macOS Docker delegation".to_owned()
        })?;
        let cid_file = state_dir.join("docker.cid");
        let mut spec = build_macos_docker_spec(&workspace_root, opts.port, &cid_file, opts.worker)?;
        if opts.workers > 1 {
            spec.args.push("--workers".to_owned());
            spec.args.push(opts.workers.to_string());
        }
        if opts.worker == WorkerKind::Warden {
            if !opts.net {
                spec.args.push("--no-net".to_owned());
            } else {
                if let Some(uplink) = opts.egress_uplink {
                    spec.args.push("--egress-uplink".to_owned());
                    spec.args.push(uplink.as_str().to_owned());
                }
                if let Some(tenant) = opts.net_tenant {
                    spec.args.push("--net-tenant".to_owned());
                    spec.args.push(tenant.to_string());
                }
                for block in &opts.net_egress_blocks {
                    spec.args.push("--net-egress-block".to_owned());
                    spec.args.push(block.clone());
                }
                for cidr in &opts.egress_uplink_allow {
                    spec.args.push("--egress-uplink-allow".to_owned());
                    spec.args.push(cidr.clone());
                }
                for cidr in &opts.egress_uplink_deny {
                    spec.args.push("--egress-uplink-deny".to_owned());
                    spec.args.push(cidr.clone());
                }
            }
            if opts.data_relay {
                spec.args.push("--data-relay".to_owned());
            }
        }
        let mut cmd = Command::new(&spec.program);
        cmd.current_dir(&workspace_root).args(&spec.args);
        let mut children = vec![ChildGuard::spawn(
            &mut cmd,
            "docker rvisor-dev:arm64",
            opts.log_dir.as_deref(),
        )?];
        let docker_cid = DockerCidGuard { cid_file };

        wait_for_health(
            spec.api_addr,
            &mut children,
            opts.startup_timeout,
            opts.api_key.as_deref(),
            shutdown,
            0,
        )?;
        return Ok(RealParts {
            edge: None,
            api_addr: spec.api_addr,
            rpc_addr: None,
            data_addr: None,
            data_socket: None,
            data_worker_socket: None,
            data_bridge: None,
            data_worker_socket_guard: None,
            backend: EffectiveBackend::RealMacosDocker,
            children,
            docker_cid: Some(docker_cid),
            guest: None,
            shell_guest: None,
            vivid: None,
        });
    }

    // 1. Prefer `rvisor-local-stack` binary when present (and using a single default warden worker).
    let want_vivid = opts.want_vivid();
    if opts.worker == WorkerKind::Warden
        && opts.workers == 1
        && opts.api_key.is_none()
        && !want_shell
        && !opts.has_custom_net_config()
        && !opts.data_relay
        && !opts.edge
        && !want_vivid
        && let Some(local_stack_bin) = find_binary("rvisor-local-stack", opts.bin_dir.as_deref())
    {
        let internal_addr_file = state_dir.join("local-stack.addr");
        let mut cmd = Command::new(&local_stack_bin);
        cmd.arg("--listen")
            .arg(SocketAddr::new(opts.bind_host, opts.port).to_string())
            .arg("--state-dir")
            .arg(state_dir)
            .arg("--addr-file")
            .arg(&internal_addr_file);
        let mut child = ChildGuard::spawn(&mut cmd, "rvisor-local-stack", opts.log_dir.as_deref())?;
        let bound_addr = wait_for_addr_or_stdout(
            &internal_addr_file,
            &mut child,
            "rvisor-local-stack",
            opts.startup_timeout,
            shutdown,
        )?;
        let api_addr = client_addr_for_bind(bound_addr);
        let mut children = vec![child];
        wait_for_health(
            api_addr,
            &mut children,
            opts.startup_timeout,
            opts.api_key.as_deref(),
            shutdown,
            0,
        )?;
        return Ok(RealParts {
            edge: None,
            api_addr,
            rpc_addr: None,
            data_addr: None,
            data_socket: None,
            data_worker_socket: None,
            data_bridge: None,
            data_worker_socket_guard: None,
            backend: EffectiveBackend::RealLocalStack,
            children,
            docker_cid: None,
            guest: None,
            shell_guest: None,
            vivid: None,
        });
    }

    // 2. Direct orchestration of step-0 control plane + worker binaries.
    let sched_bin =
        find_binary("rvisor-infra-scheduler", opts.bin_dir.as_deref()).ok_or_else(|| {
            "missing `rvisor-infra-scheduler` binary (build workspace or use `--mode sim`)"
                .to_owned()
        })?;
    let api_bin = find_binary("rvisor-infra-api", opts.bin_dir.as_deref()).ok_or_else(|| {
        "missing `rvisor-infra-api` binary (build workspace or use `--mode sim`)".to_owned()
    })?;

    let worker_bins = match opts.worker {
        WorkerKind::Warden => {
            let worker_bin = find_binary("rvisor-worker", opts.bin_dir.as_deref())
                .ok_or_else(|| "missing `rvisor-worker` binary (build workspace or use `--worker null` / `--mode sim`)".to_owned())?;
            let warden_bin = find_binary("rvisor-warden", opts.bin_dir.as_deref())
                .ok_or_else(|| "missing `rvisor-warden` binary (build workspace or use `--worker null` / `--mode sim`)".to_owned())?;
            WorkerBins::Warden {
                worker_bin,
                warden_bin,
            }
        }
        WorkerKind::Null => {
            let bench_bin = find_binary("rvisor-bench", opts.bin_dir.as_deref())
                .ok_or_else(|| "missing `rvisor-bench` binary for `--worker null`".to_owned())?;
            WorkerBins::Null { bench_bin }
        }
    };

    let sched_state = state_dir.join("sched-state");
    let api_state = state_dir.join("api-state");
    let blob_dir = state_dir.join("blobs");
    for d in [&sched_state, &api_state, &blob_dir] {
        fs::create_dir_all(d).map_err(|e| format!("failed to create `{}`: {e}", d.display()))?;
    }

    let (guest, shell_guest, vivid) = match &worker_bins {
        WorkerBins::Warden { worker_bin, .. } => {
            let dir = find_fixtures_dir(opts.fixtures_dir.as_deref(), worker_bin)?;
            let guest = seed_fixture_blobs(&blob_dir, &dir)?;
            let shell_guest = if want_shell {
                let tarball = find_ubuntu_tarball(opts.ubuntu_tarball.as_deref(), worker_bin)?;
                Some(seed_ubuntu_shell_blob(&blob_dir, &tarball)?)
            } else {
                None
            };
            let vivid = if want_vivid {
                Some(resolve_vivid_wiring(opts, worker_bin, state_dir)?)
            } else {
                None
            };
            (Some(guest), shell_guest, vivid)
        }
        WorkerBins::Null { .. } => (None, None, None),
    };

    let peer_key_file = if matches!(worker_bins, WorkerBins::Warden { .. }) {
        let path = state_dir.join("peer.key");
        write_ephemeral_key_file(&path)?;
        Some(path)
    } else {
        None
    };

    let sched_addr_file = state_dir.join("sched.addr");
    let api_addr_file = state_dir.join("api.addr");
    for path in [&sched_addr_file, &api_addr_file] {
        if let Err(e) = fs::remove_file(path)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(format!("failed to remove stale `{}`: {e}", path.display()));
        }
    }

    let edge_secrets = if opts.edge {
        Some(
            TempDirGuard::new("rvisor-edge")
                .map_err(|e| format!("failed to create edge credential directory: {e}"))?,
        )
    } else {
        None
    };
    let tunnel_key = edge_secrets.as_ref().map(|d| d.path().join("tunnel.key"));
    if let Some(path) = &tunnel_key {
        write_ephemeral_key_file(path)?;
    }
    let mut sched_cmd = build_scheduler_command(
        &sched_bin,
        &sched_state,
        &sched_addr_file,
        tunnel_key.as_deref(),
    );
    let mut sched_child = ChildGuard::spawn(
        &mut sched_cmd,
        "rvisor-infra-scheduler",
        opts.log_dir.as_deref(),
    )?;
    let sched_addr = wait_for_addr_or_stdout(
        &sched_addr_file,
        &mut sched_child,
        "rvisor-infra-scheduler",
        opts.startup_timeout,
        shutdown,
    )?;

    let api_blob_dir =
        matches!(worker_bins, WorkerBins::Warden { .. }).then_some(blob_dir.as_path());
    let mut api_cmd = build_api_command(
        &api_bin,
        sched_addr,
        &api_state,
        &api_addr_file,
        peer_key_file.as_deref(),
        api_blob_dir,
        shell_guest.as_ref(),
        opts,
    );
    let mut api_child =
        ChildGuard::spawn(&mut api_cmd, "rvisor-infra-api", opts.log_dir.as_deref())?;
    let bound_api_addr = wait_for_addr_or_stdout(
        &api_addr_file,
        &mut api_child,
        "rvisor-infra-api",
        opts.startup_timeout,
        shutdown,
    )?;
    let api_addr = client_addr_for_bind(bound_api_addr);
    let rpc_addr = wait_for_rpc_listen(&mut api_child, opts.startup_timeout, shutdown)?
        .map(client_addr_for_bind);

    let mut children = Vec::with_capacity(4 + opts.workers);
    children.push(sched_child);
    children.push(api_child);
    let edge = if let Some(secrets) = &edge_secrets {
        let (edge, child) = start_edge(
            opts,
            state_dir,
            api_addr,
            sched_addr.port(),
            secrets.path(),
            shutdown,
        )?;
        children.push(child);
        Some(edge)
    } else {
        None
    };

    // Start `rvisor-infra-data` before spawning workers so `--worker real` can wire either:
    // - `--data-relay`: `rvisor-worker --personality data` relay (`--data-worker-socket`), or
    // - default: in-process Unix->TCP `DataUnixBridge` (`--data-socket`).
    // Shutdown reverses `children` to tear down workers -> data relay -> `rvisor-infra-data`.
    let require_data = opts.data_relay && matches!(worker_bins, WorkerBins::Warden { .. });
    let mut data_addr = None;
    let mut data_socket = None;
    let mut data_worker_socket = None;
    let mut data_bridge = None;
    let mut data_worker_socket_guard = None;
    if let Some((addr, data_child)) = start_data_service(opts, state_dir, shutdown, require_data)? {
        data_addr = Some(addr);
        children.push(data_child);
        if let WorkerBins::Warden { worker_bin, .. } = &worker_bins {
            if opts.data_relay {
                let guard = UnixSocketPathGuard::allocate(
                    state_dir,
                    "data-worker.sock",
                    "rv-dw",
                    "dw.sock",
                )?;
                let sock_path = guard.path().to_path_buf();
                if let Err(e) = fs::remove_file(&sock_path)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    return Err(format!(
                        "failed to remove stale data relay socket `{}`: {e}",
                        sock_path.display()
                    ));
                }
                let mut relay_cmd = build_data_relay_command(worker_bin, &sock_path, addr);
                let mut relay_child = ChildGuard::spawn_with_stdin(
                    &mut relay_cmd,
                    "rvisor-worker-data",
                    opts.log_dir.as_deref(),
                )?;
                wait_for_unix_socket(
                    &sock_path,
                    &mut relay_child,
                    "rvisor-worker-data",
                    opts.startup_timeout,
                    shutdown,
                )?;
                children.push(relay_child);
                data_worker_socket = Some(sock_path);
                data_worker_socket_guard = Some(guard);
            } else {
                match DataUnixBridge::start(state_dir, addr) {
                    Ok(bridge) => {
                        data_socket = Some(bridge.socket_path().to_path_buf());
                        data_bridge = Some(bridge);
                    }
                    Err(reason) => {
                        eprintln!(
                            "[rvisor local] failed to start data Unix socket bridge ({reason}); continuing without in-sandbox /run/rvisor/data."
                        );
                    }
                }
            }
        }
    }

    let worker_data_socket = if let Some(ref sock) = data_worker_socket {
        Some(WorkerDataSocket::Relay(sock.as_path()))
    } else {
        data_socket.as_deref().map(WorkerDataSocket::Direct)
    };

    for idx in 0..opts.workers {
        let worker_child = match &worker_bins {
            WorkerBins::Warden {
                worker_bin,
                warden_bin,
            } => {
                let journal_dir = if opts.workers == 1 {
                    state_dir.join("worker-journal")
                } else {
                    state_dir.join(format!("worker-journal-{idx}"))
                };
                fs::create_dir_all(&journal_dir)
                    .map_err(|e| format!("failed to create `{}`: {e}", journal_dir.display()))?;
                let identity = (opts.workers > 1).then(|| format!("local-worker-{idx}"));
                let mut cmd = build_worker_command(
                    worker_bin,
                    warden_bin,
                    sched_addr,
                    &blob_dir,
                    &journal_dir,
                    peer_key_file.as_deref(),
                    worker_data_socket,
                    vivid.as_ref(),
                    identity.as_deref(),
                    opts,
                );
                if let Some(edge) = &edge {
                    add_worker_edge(&mut cmd, edge.tunnel);
                }
                let label = if opts.workers == 1 {
                    "rvisor-worker".to_owned()
                } else {
                    format!("rvisor-worker-{idx}")
                };
                ChildGuard::spawn(&mut cmd, label, opts.log_dir.as_deref())?
            }
            WorkerBins::Null { bench_bin } => {
                let identity = if opts.workers == 1 {
                    "local-null-worker".to_owned()
                } else {
                    format!("local-null-worker-{idx}")
                };
                let label = if opts.workers == 1 {
                    "rvisor-bench null-worker".to_owned()
                } else {
                    format!("rvisor-bench null-worker-{idx}")
                };
                let mut cmd = Command::new(bench_bin);
                cmd.arg("null-worker")
                    .arg("--control-plane")
                    .arg(sched_addr.to_string())
                    .arg("--listen")
                    .arg("127.0.0.1:0")
                    .arg("--capacity")
                    .arg(opts.null_worker_capacity.to_string())
                    .arg("--identity")
                    .arg(&identity);
                let mut child = ChildGuard::spawn(&mut cmd, label, opts.log_dir.as_deref())?;
                child.finish_on_term = true;
                child
            }
        };
        children.push(worker_child);
    }

    let min_workers = if guest.is_some() || opts.workers > 1 {
        opts.workers
    } else {
        0
    };
    wait_for_health(
        api_addr,
        &mut children,
        opts.startup_timeout,
        opts.api_key.as_deref(),
        shutdown,
        min_workers,
    )?;
    if let Some(dir) = edge_secrets {
        dir.remove()
            .map_err(|e| format!("remove edge credential directory: {e}"))?;
    }

    Ok(RealParts {
        edge,
        api_addr,
        rpc_addr,
        data_addr,
        data_socket,
        data_worker_socket,
        data_bridge,
        data_worker_socket_guard,
        backend: EffectiveBackend::RealDirect,
        children,
        docker_cid: None,
        guest,
        shell_guest,
        vivid,
    })
}

enum WorkerBins {
    Warden {
        worker_bin: PathBuf,
        warden_bin: PathBuf,
    },
    Null {
        bench_bin: PathBuf,
    },
}

fn try_start_data_service(
    opts: &LocalUpOptions,
    state_dir: &Path,
    shutdown: Option<&AtomicBool>,
) -> Result<Option<(SocketAddr, ChildGuard)>, String> {
    start_data_service(opts, state_dir, shutdown, false)
}

fn start_data_service(
    opts: &LocalUpOptions,
    state_dir: &Path,
    shutdown: Option<&AtomicBool>,
    required: bool,
) -> Result<Option<(SocketAddr, ChildGuard)>, String> {
    if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
        return Err(
            "interrupted by shutdown signal before starting `rvisor-infra-data`".to_string(),
        );
    }

    let Some(data_bin) = find_binary("rvisor-infra-data", opts.bin_dir.as_deref()) else {
        if required {
            return Err(
                "`--data-relay` requires `rvisor-infra-data` binary (build with `cargo build --bin rvisor-infra-data`)"
                    .to_owned(),
            );
        }
        eprintln!(
            "[rvisor local] `rvisor-infra-data` binary not found; continuing without data service."
        );
        return Ok(None);
    };

    let data_state = state_dir.join("data-state");
    if let Err(e) = fs::create_dir_all(&data_state) {
        if required {
            return Err(format!(
                "`--data-relay` failed to create `{}`: {e}",
                data_state.display()
            ));
        }
        eprintln!(
            "[rvisor local] failed to create `{}` ({e}); continuing without data service.",
            data_state.display()
        );
        return Ok(None);
    }
    let data_addr_file = state_dir.join("data.addr");
    if let Err(e) = fs::remove_file(&data_addr_file)
        && e.kind() != io::ErrorKind::NotFound
    {
        if required {
            return Err(format!(
                "`--data-relay` failed to remove stale `{}`: {e}",
                data_addr_file.display()
            ));
        }
        eprintln!(
            "[rvisor local] failed to remove stale `{}` ({e}); continuing without data service.",
            data_addr_file.display()
        );
        return Ok(None);
    }

    let mut cmd = Command::new(&data_bin);
    cmd.arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--state-dir")
        .arg(&data_state)
        .arg("--addr-file")
        .arg(&data_addr_file);

    // A log file that cannot be opened is an error even when the data service is optional.
    let logs = opts
        .log_dir
        .as_deref()
        .map(|dir| open_child_logs(dir, "rvisor-infra-data"))
        .transpose()?;
    let mut child = match ChildGuard::spawn_with_logs(
        &mut cmd,
        "rvisor-infra-data".into(),
        logs,
        false,
    ) {
        Ok(c) => c,
        Err(reason) => {
            if required {
                return Err(format!(
                    "`--data-relay` failed to spawn `rvisor-infra-data`: {reason}"
                ));
            }
            eprintln!(
                "[rvisor local] failed to spawn `rvisor-infra-data` ({reason}); continuing without data service."
            );
            return Ok(None);
        }
    };

    match wait_for_addr_or_stdout(
        &data_addr_file,
        &mut child,
        "rvisor-infra-data",
        opts.startup_timeout,
        shutdown,
    ) {
        Ok(bound_addr) => Ok(Some((client_addr_for_bind(bound_addr), child))),
        Err(reason) => {
            if required || shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
                return Err(if required {
                    format!("`--data-relay` requires `rvisor-infra-data`, which failed: {reason}")
                } else {
                    reason
                });
            }
            eprintln!(
                "[rvisor local] `rvisor-infra-data` not ready ({reason}); continuing without data service."
            );
            Ok(None)
        }
    }
}

#[cfg(unix)]
fn wait_for_unix_socket(
    socket_path: &Path,
    child: &mut ChildGuard,
    label: &str,
    timeout: Duration,
    shutdown: Option<&AtomicBool>,
) -> Result<(), String> {
    use std::os::unix::net::UnixStream;

    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(format!(
                "interrupted by shutdown signal while starting `{label}`"
            ));
        }
        if let Ok(Some(status)) = child.try_wait() {
            let stderr = child.stderr_snapshot();
            let detail = stderr.trim();
            return Err(format!(
                "`{label}` exited early with {status}{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({detail})")
                }
            ));
        }
        if UnixStream::connect(socket_path).is_ok() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    let stderr = child.stderr_snapshot();
    Err(format!(
        "`{label}` did not accept connections on `{}` within {:?}{}",
        socket_path.display(),
        timeout,
        if stderr.trim().is_empty() {
            String::new()
        } else {
            format!(" (stderr: {})", stderr.trim())
        }
    ))
}

#[cfg(not(unix))]
fn wait_for_unix_socket(
    _socket_path: &Path,
    _child: &mut ChildGuard,
    _label: &str,
    _timeout: Duration,
    _shutdown: Option<&AtomicBool>,
) -> Result<(), String> {
    Err("Unix domain sockets are unsupported on this platform".to_owned())
}

fn wait_for_addr_or_stdout(
    addr_file: &Path,
    child: &mut ChildGuard,
    label: &str,
    timeout: Duration,
    shutdown: Option<&AtomicBool>,
) -> Result<SocketAddr, String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(format!(
                "interrupted by shutdown signal while starting `{label}`"
            ));
        }
        if let Ok(content) = fs::read_to_string(addr_file)
            && let Some(addr) = parse_addr_hint(&content)
        {
            return Ok(addr);
        }
        let stdout = child.stdout_snapshot();
        if let Some(addr) = parse_addr_hint(&stdout) {
            return Ok(addr);
        }
        if let Ok(Some(status)) = child.try_wait() {
            let stderr = child.stderr_snapshot();
            let detail = stderr.trim();
            return Err(format!(
                "`{label}` exited early with {status}{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({detail})")
                }
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
    let stderr = child.stderr_snapshot();
    Err(format!(
        "`{label}` did not report a bound address within {:?}{}",
        timeout,
        if stderr.trim().is_empty() {
            String::new()
        } else {
            format!(" (stderr: {})", stderr.trim())
        }
    ))
}

/// `rvisor-infra-api` prints `listening=<addr>` and then `rpc_listen=<addr>`; a server without
/// RVRP prints only the first, and the stack stays HTTP-only.
fn wait_for_rpc_listen(
    child: &mut ChildGuard,
    timeout: Duration,
    shutdown: Option<&AtomicBool>,
) -> Result<Option<SocketAddr>, String> {
    let deadline = Instant::now() + timeout;
    let mut grace = None;
    loop {
        let stdout = child.stdout_snapshot();
        if let Some(addr) = stdout
            .lines()
            .find_map(|l| l.trim().strip_prefix("rpc_listen=")?.parse().ok())
        {
            return Ok(Some(addr));
        }
        if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err("interrupted by shutdown signal while starting `rvisor-infra-api`".into());
        }
        let now = Instant::now();
        if grace.is_none() && stdout.contains("listening=") {
            grace = Some(now + Duration::from_millis(500));
        }
        if grace.is_some_and(|g| now >= g)
            || now >= deadline
            || matches!(child.try_wait(), Ok(Some(_)))
        {
            eprintln!(
                "[rvisor local] `rvisor-infra-api` did not report `rpc_listen=`; RVRP disabled (HTTP only)."
            );
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Extract a bound `SocketAddr` from an addr-file or stdout line such as
/// `127.0.0.1:42100`, `listening=127.0.0.1:42100`, or `RVISOR_API_URL=http://127.0.0.1:42100`.
pub fn parse_addr_hint(text: &str) -> Option<SocketAddr> {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(addr) = line.parse::<SocketAddr>() {
            return Some(addr);
        }
        if let Some(val) = line.strip_prefix("listening=")
            && let Ok(addr) = val.trim().parse::<SocketAddr>()
        {
            return Some(addr);
        }
        if let Some(val) = line.strip_prefix("RVISOR_API_URL=")
            && let Some(host_port) = val.trim().strip_prefix("http://")
            && let Ok(addr) = host_port.trim_end_matches('/').parse::<SocketAddr>()
        {
            return Some(addr);
        }
        if let Some(val) = line.strip_prefix("RVISOR_DATA_URL=") {
            let trimmed = val.trim();
            let host_port = trimmed
                .strip_prefix("rvdt://")
                .or_else(|| trimmed.strip_prefix("tcp://"))
                .unwrap_or(trimmed);
            if let Ok(addr) = host_port.trim_end_matches('/').parse::<SocketAddr>() {
                return Some(addr);
            }
        }
    }
    None
}

fn wait_for_health(
    api_addr: SocketAddr,
    children: &mut [ChildGuard],
    timeout: Duration,
    api_key: Option<&str>,
    shutdown: Option<&AtomicBool>,
    min_workers: usize,
) -> Result<(), String> {
    let mut cfg = ClientConfig::new(format!("http://{api_addr}"))
        .with_connect_timeout(Duration::from_millis(300))
        .with_request_timeout(Duration::from_secs(1));
    if let Some(key) = api_key {
        cfg = cfg.with_api_key(key);
    }
    let client = Client::new(cfg).map_err(|e| e.to_string())?;

    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err("interrupted by shutdown signal while waiting for /healthz".to_owned());
        }
        for child in children.iter_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                let stderr = child.stderr_snapshot();
                let detail = stderr.trim();
                return Err(format!(
                    "`{}` exited early while waiting for /healthz ({status}){}",
                    child.label(),
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    }
                ));
            }
        }
        if let Ok(health) = client.health()
            && health.is_ok()
            && (min_workers == 0 || client.list_workers().is_ok_and(|w| w.len() >= min_workers))
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(format!(
        "API at http://{api_addr}/healthz did not become healthy{} within {timeout:?}",
        if min_workers == 0 {
            String::new()
        } else if min_workers == 1 {
            " with a joined worker".to_owned()
        } else {
            format!(" with {min_workers} joined workers")
        }
    ))
}

/// Locate a workspace or PATH binary.
pub fn find_binary(name: &str, bin_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = bin_dir {
        let candidate = dir.join(name);
        return candidate.is_file().then_some(candidate);
    }

    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let direct = dir.join(name);
        if direct.is_file() {
            return Some(direct);
        }
        // When invoked from `<target>/<profile>/deps/<test-bin>`, check `<target>/<profile>`.
        if dir.file_name().and_then(|s| s.to_str()) == Some("deps")
            && let Some(profile_dir) = dir.parent()
        {
            let sibling = profile_dir.join(name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }

    if let Some(root) = find_workspace_root() {
        for profile in ["debug", "release"] {
            let candidate = root.join("target").join(profile).join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn find_workspace_root() -> Option<PathBuf> {
    if let Ok(cwd) = env::current_dir() {
        let mut cur: Option<&Path> = Some(cwd.as_path());
        while let Some(dir) = cur {
            if dir.join("Cargo.toml").is_file() && dir.join("crates").is_dir() {
                return Some(dir.to_path_buf());
            }
            cur = dir.parent();
        }
    }
    None
}

fn client_addr_for_bind(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        match addr.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port()),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port()),
        }
    } else {
        addr
    }
}

fn write_file_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory `{}`: {e}", parent.display()))?;
    }
    static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("rvisor");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let failed = |e| format!("failed to write `{}`: {e}", tmp_path.display());
    let mut file = std::os::unix::fs::OpenOptionsExt::mode(
        fs::OpenOptions::new().write(true).create_new(true),
        0o600,
    )
    .open(&tmp_path)
    .map_err(failed)?;
    if let Err(e) = file.write_all(content.as_bytes()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(failed(e));
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to atomically move `{}`: {e}",
            path.display()
        ));
    }
    Ok(())
}

/// Summary produced by `rvisor local smoke`.
#[derive(Clone, Debug)]
pub struct SmokeReport {
    pub backend: EffectiveBackend,
    pub strict_g1: bool,
    pub api_url: String,
    pub rpc_url: Option<String>,
    pub job_id: String,
    pub idempotent_retry_matched: bool,
    pub workers_count: usize,
    pub terminate_status: String,
    pub exit_code: i32,
    pub exit_count: u64,
    pub m2_m3_status: String,
    pub guest: Option<String>,
    pub create_to_ready_us: Option<u64>,
    pub terminate_to_exit_us: Option<u64>,
    pub sigterm_retried: bool,
    pub elapsed_ms: u64,
}

impl SmokeReport {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("ok".into(), JsonValue::Bool(true));
        obj.insert("backend".into(), JsonValue::from(self.backend.as_str()));
        obj.insert("simulator".into(), JsonValue::Bool(self.backend.is_sim()));
        obj.insert("strict_g1".into(), JsonValue::Bool(self.strict_g1));
        obj.insert("api_url".into(), JsonValue::from(self.api_url.as_str()));
        obj.insert(
            "rpc_url".into(),
            self.rpc_url
                .as_deref()
                .map_or(JsonValue::Null, JsonValue::from),
        );
        obj.insert("job_id".into(), JsonValue::from(self.job_id.as_str()));
        obj.insert(
            "idempotent_retry_matched".into(),
            JsonValue::Bool(self.idempotent_retry_matched),
        );
        obj.insert(
            "workers_count".into(),
            JsonValue::from(self.workers_count as u64),
        );
        obj.insert(
            "terminate_status".into(),
            JsonValue::from(self.terminate_status.as_str()),
        );
        obj.insert("exit_code".into(), JsonValue::from(self.exit_code));
        obj.insert("exit_count".into(), JsonValue::from(self.exit_count));
        obj.insert(
            "m2_m3_status".into(),
            JsonValue::from(self.m2_m3_status.as_str()),
        );
        if let Some(ref guest) = self.guest {
            obj.insert("guest".into(), JsonValue::from(guest.as_str()));
        }
        if let Some(us) = self.create_to_ready_us {
            obj.insert("create_to_ready_us".into(), JsonValue::from(us));
        }
        if let Some(us) = self.terminate_to_exit_us {
            obj.insert("terminate_to_exit_us".into(), JsonValue::from(us));
        }
        obj.insert(
            "sigterm_retried".into(),
            JsonValue::Bool(self.sigterm_retried),
        );
        obj.insert("elapsed_ms".into(), JsonValue::from(self.elapsed_ms));
        JsonValue::Object(obj)
    }
}

/// Warden `Ready` precedes the guest's own `rt_sigaction(SIGTERM)`, so wait before terminating.
/// Issue #338 tracks a guest-driven ready signal to replace both settles.
pub const GUEST_SIGTERM_SETTLE: Duration = Duration::from_millis(250);
pub const GUEST_SIGTERM_RETRY_SETTLE: Duration = Duration::from_secs(1);
/// `128 + SIGTERM`: the guest died by the default action before installing its handler.
pub const SIGTERM_DEFAULT_EXIT: i32 = 143;

/// Run an end-to-end smoke suite against a fresh ephemeral local stack and cleanly tear it down.
pub fn run_local_smoke(opts: &LocalUpOptions) -> Result<SmokeReport, String> {
    let start = Instant::now();
    let shutdown = install_termination_flag();
    let stack = LocalStack::start_with_shutdown(opts, Some(&shutdown))?;

    if stack.backend().is_sim() {
        eprintln!(
            "[rvisor local smoke] SIMULATOR MODE: verifying API v1 contract against in-process simulator (NOT a real warden)."
        );
    } else {
        eprintln!(
            "[rvisor local smoke] running against {} at {}",
            stack.backend().as_str(),
            stack.api_url()
        );
    }

    let mut cfg = ClientConfig::new(stack.api_url());
    if let Some(ref key) = opts.api_key {
        cfg = cfg.with_api_key(key);
    }
    if let Some(rpc_url) = stack.rpc_url() {
        cfg = cfg.with_rpc_url(rpc_url);
    }
    let client = Client::new(cfg).map_err(|e| e.to_string())?;

    // 1. Health check.
    let health = client
        .health()
        .map_err(|e| format!("health check failed: {e}"))?;
    if !health.is_ok() {
        return Err(format!(
            "healthz returned non-ok status `{}`",
            health.status
        ));
    }

    // 2. Create + idempotent retry. A seeded real guest is created with `wait_ready`.
    let req_id = generate_request_id();
    let mut create_req = CreateSandboxRequest::new()
        .with_request_id(req_id)
        .with_image("rvisor/smoke")
        .with_tier(JobTier::OnDemand)
        .with_preemption_outcome(PreemptionOutcome::Move);
    if let Some(guest) = stack.guest() {
        create_req = create_req
            .with_spec_digest(guest.spec_digest)
            .with_image_digest(guest.image_digest)
            .with_wait_ready(true);
    }
    let create_start = Instant::now();
    let created = client
        .create_sandbox(&create_req)
        .map_err(|e| format!("create failed: {e}"))?;
    let create_to_ready = create_start.elapsed();
    let retry = client
        .create_sandbox(&create_req)
        .map_err(|e| format!("idempotent create retry failed: {e}"))?;
    if created.job_id != retry.job_id {
        return Err(format!(
            "idempotent retry returned different job_id ({} vs {})",
            created.id_string(),
            retry.id_string()
        ));
    }

    // 3. Get, list, workers.
    let fetched = client
        .get_sandbox(created.job_id)
        .map_err(|e| format!("get_sandbox failed: {e}"))?;
    if fetched.job_id != created.job_id {
        return Err("get_sandbox returned mismatched job_id".into());
    }
    if stack.guest().is_some() && fetched.state != "running" {
        return Err(format!(
            "expected real guest to be running after wait_ready create, got state `{}`",
            fetched.state
        ));
    }
    let listed = client
        .list_sandboxes()
        .map_err(|e| format!("list_sandboxes failed: {e}"))?;
    if !listed.iter().any(|s| s.job_id == created.job_id) {
        return Err("created sandbox not found in list_sandboxes".into());
    }
    let workers = client
        .list_workers()
        .map_err(|e| format!("list_workers failed: {e}"))?;

    // 4. Probe M2/M3 endpoints before terminate (verify 501 in strict G1, or simulated responses).
    let m2_m3_status = if opts.strict_g1 {
        let exec_err = client
            .exec_sandbox(created.job_id, &ExecRequest::new(["echo", "smoke"]))
            .err()
            .ok_or_else(|| "expected 501 for exec in --strict-g1 mode".to_owned())?;
        if !exec_err.is_not_implemented() {
            return Err(format!(
                "expected 501 for exec in --strict-g1, got: {exec_err}"
            ));
        }
        let snap_err = client
            .snapshot_sandbox(created.job_id, &SnapshotRequest::new(SnapshotMode::Pass))
            .err()
            .ok_or_else(|| "expected 501 for snapshot in --strict-g1 mode".to_owned())?;
        if !snap_err.is_not_implemented() {
            return Err(format!(
                "expected 501 for snapshot in --strict-g1, got: {snap_err}"
            ));
        }
        // The API serves fork; only the simulator still refuses it in this mode.
        if stack.backend().is_sim() {
            let fork_err = client
                .fork_sandbox(created.job_id, &ForkRequest::new())
                .err()
                .ok_or_else(|| "expected 501 for fork in --strict-g1 mode".to_owned())?;
            if !fork_err.is_not_implemented() {
                return Err(format!(
                    "expected 501 for fork in --strict-g1, got: {fork_err}"
                ));
            }
        }
        "strict-g1-501".to_owned()
    } else if stack.backend().is_sim() {
        let exec_resp = client
            .exec_sandbox(created.job_id, &ExecRequest::new(["echo", "smoke"]))
            .map_err(|e| format!("sim exec failed: {e}"))?;
        if exec_resp.exit_code != 0 || exec_resp.stdout.trim() != "smoke" {
            return Err(format!("unexpected sim exec output: {exec_resp:?}"));
        }
        let snap = client
            .snapshot_sandbox(created.job_id, &SnapshotRequest::new(SnapshotMode::Pass))
            .map_err(|e| format!("sim snapshot failed: {e}"))?;
        if snap.snapshot_id.is_empty() {
            return Err("empty snapshot_id from sim snapshot".into());
        }
        let forked = client
            .fork_sandbox(created.job_id, &ForkRequest::new())
            .map_err(|e| format!("sim fork failed: {e}"))?;
        let _ = client.terminate_sandbox(forked.job_id, None);
        "simulated-ok".to_owned()
    } else {
        "skipped-real-g1".to_owned()
    };

    // 5. Terminate + verify exact-once exit (exit_code=0, exit_count=1).
    let sigterm = |job_id, settle| -> Result<_, String> {
        if stack.guest().is_some() {
            thread::sleep(settle);
        }
        let term_start = Instant::now();
        let term = client
            .terminate_sandbox(job_id, Some(5000))
            .map_err(|e| format!("terminate failed: {e}"))?;
        let exited = client
            .wait_for_exit(
                job_id,
                WaitOptions::new()
                    .with_poll_interval(Duration::from_millis(5))
                    .with_timeout(Duration::from_secs(10)),
            )
            .map_err(|e| format!("wait_for_exit failed: {e}"))?;
        let exit = exited
            .exit
            .ok_or_else(|| "sandbox reported exited without exit record".to_owned())?;
        Ok((term, exit, term_start.elapsed()))
    };
    let mut job_id = created.job_id;
    let (mut term, mut exit, mut terminate_to_exit) = sigterm(job_id, GUEST_SIGTERM_SETTLE)?;
    let sigterm_retried = stack.guest().is_some() && exit.exit_code == SIGTERM_DEFAULT_EXIT;
    if sigterm_retried {
        eprintln!(
            "[rvisor local smoke] guest {} exited {SIGTERM_DEFAULT_EXIT}: SIGTERM beat its handler; retrying once with a fresh guest",
            created.id_string()
        );
        let retry_req = create_req.clone().with_request_id(generate_request_id());
        job_id = client
            .create_sandbox(&retry_req)
            .map_err(|e| format!("retry create failed: {e}"))?
            .job_id;
        (term, exit, terminate_to_exit) = sigterm(job_id, GUEST_SIGTERM_RETRY_SETTLE)?;
    }
    if exit.exit_code != 0 || exit.exit_count != 1 {
        return Err(format!(
            "expected exit_code=0 and exit_count=1, got exit_code={} exit_count={}",
            exit.exit_code, exit.exit_count
        ));
    }

    // Second terminate should report already_exited and preserve exit_count=1.
    let term2 = client
        .terminate_sandbox(job_id, None)
        .map_err(|e| format!("second terminate failed: {e}"))?;
    if term2.status != TerminateOutcome::AlreadyExited {
        return Err(format!(
            "expected second terminate to report already_exited, got {:?}",
            term2.status
        ));
    }

    Ok(SmokeReport {
        backend: stack.backend(),
        strict_g1: stack.strict_g1(),
        api_url: stack.api_url().to_owned(),
        rpc_url: stack.rpc_url().map(ToOwned::to_owned),
        job_id: job_id.to_string(),
        idempotent_retry_matched: true,
        workers_count: workers.len(),
        terminate_status: term.status.as_str().to_owned(),
        exit_code: exit.exit_code,
        exit_count: exit.exit_count,
        m2_m3_status,
        guest: stack.guest().map(|g| g.name.clone()),
        create_to_ready_us: stack.guest().map(|_| create_to_ready.as_micros() as u64),
        terminate_to_exit_us: stack.guest().map(|_| terminate_to_exit.as_micros() as u64),
        sigterm_retried,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Written by a child: a file this process wrote can still be open for writing in another
    /// test's forked child when it is executed, which fails with `ETXTBSY`.
    fn write_script(path: &Path, text: &str) {
        let status = Command::new("sh")
            .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
            .arg(path)
            .arg(text)
            .status()
            .expect("run sh");
        assert!(status.success(), "write {}", path.display());
    }

    #[test]
    fn client_url_keeps_an_unspecified_bind_unspecified() {
        let bound = SocketAddr::from(([127, 0, 0, 1], 7411));
        for (host, http_url, rpc_url) in [
            ("0.0.0.0", "http://0.0.0.0:7411", "rvrp://0.0.0.0:7411"),
            ("::", "http://[::]:7411", "rvrp://[::]:7411"),
            (
                "127.0.0.1",
                "http://127.0.0.1:7411",
                "rvrp://127.0.0.1:7411",
            ),
        ] {
            let bind_host: IpAddr = host.parse().unwrap();
            assert_eq!(client_api_url(bind_host, bound), http_url);
            assert_eq!(client_rpc_url(bind_host, bound), rpc_url);
        }
        let specific = SocketAddr::from(([192, 0, 2, 10], 7411));
        assert_eq!(
            client_api_url(specific.ip(), specific),
            "http://192.0.2.10:7411"
        );
        assert_eq!(
            client_rpc_url(specific.ip(), specific),
            "rvrp://192.0.2.10:7411"
        );
    }

    #[test]
    fn scheduler_command_omits_lease_duration_standin() {
        let cmd = build_scheduler_command(
            Path::new("/bin/rvisor-infra-scheduler"),
            Path::new("/tmp/sched-state"),
            Path::new("/tmp/sched.addr"),
            None,
        );
        let args: Vec<&str> = cmd
            .get_args()
            .map(|a| a.to_str().expect("utf-8 arg"))
            .collect();
        assert_eq!(
            args,
            [
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "/tmp/sched-state",
                "--addr-file",
                "/tmp/sched.addr",
            ]
        );
        assert!(!args.contains(&"--lease-duration-ms"));
    }

    #[test]
    fn macos_docker_spec_publishes_loopback_and_binds_container_any_addr() {
        let ws = Path::new("/tmp/fake-ws");
        let cid = Path::new("/tmp/fake-ws/docker.cid");
        let spec = build_macos_docker_spec(ws, 18080, cid, WorkerKind::Warden).unwrap();
        assert_eq!(spec.program, "docker");
        assert_eq!(spec.api_addr, SocketAddr::from(([127, 0, 0, 1], 18080)));
        // Host publish stays strictly loopback-bound.
        let p_idx = spec
            .args
            .iter()
            .position(|a| a == "-p")
            .expect("-p publish flag");
        assert_eq!(spec.args[p_idx + 1], "127.0.0.1:18080:18080");
        // Container-side listener binds 0.0.0.0 so Docker bridge traffic reaches it.
        let bh_idx = spec
            .args
            .iter()
            .position(|a| a == "--bind-host")
            .expect("--bind-host inside container");
        assert_eq!(spec.args[bh_idx + 1], "0.0.0.0");
    }

    #[test]
    fn parse_addr_hint_accepts_bare_listening_and_env_formats() {
        assert_eq!(
            parse_addr_hint("127.0.0.1:42100\n"),
            Some(SocketAddr::from(([127, 0, 0, 1], 42100)))
        );
        assert_eq!(
            parse_addr_hint("booting...\nlistening=0.0.0.0:9001\n"),
            Some(SocketAddr::from(([0, 0, 0, 0], 9001)))
        );
        assert_eq!(
            parse_addr_hint("RVISOR_API_URL=http://127.0.0.1:7777/\n"),
            Some(SocketAddr::from(([127, 0, 0, 1], 7777)))
        );
        assert_eq!(
            parse_addr_hint("RVISOR_DATA_URL=127.0.0.1:8888\n"),
            Some(SocketAddr::from(([127, 0, 0, 1], 8888)))
        );
        assert_eq!(
            parse_addr_hint("RVISOR_DATA_URL=rvdt://127.0.0.1:8889/\n"),
            Some(SocketAddr::from(([127, 0, 0, 1], 8889)))
        );
        assert_eq!(
            parse_addr_hint("RVISOR_DATA_URL=tcp://127.0.0.1:8890\n"),
            Some(SocketAddr::from(([127, 0, 0, 1], 8890)))
        );
        assert_eq!(parse_addr_hint("no address here"), None);
    }

    #[cfg(unix)]
    #[test]
    fn local_stack_starts_and_stops_data_service_when_present() {
        let tmp = TempDirGuard::new("rvisor-data-local-test").expect("temp dir");
        let bin_dir = tmp.path().join("bin");
        let state_dir = tmp.path().join("state");
        let env_file = tmp.path().join("stack.env");
        let argv_file = tmp.path().join("data.argv");
        fs::create_dir_all(&bin_dir).expect("create bin_dir");

        let fake_data = bin_dir.join("rvisor-infra-data");
        // Use `exec` so ChildGuard::drop kills the exact process with no orphan child.
        let script = format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > \"{}\"\n\
             addr_file=\"\"\n\
             while [ \"$#\" -gt 0 ]; do\n\
               if [ \"$1\" = \"--addr-file\" ]; then\n\
                 addr_file=\"$2\"\n\
                 shift 2\n\
                 continue\n\
               fi\n\
               shift\n\
             done\n\
             exec python3 -c \"import socket, sys, time; s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen(4); h, p = s.getsockname(); open(sys.argv[1], 'w').write(f'{{h}}:{{p}}\\n'); time.sleep(60)\" \"$addr_file\"\n",
            argv_file.display()
        );
        write_script(&fake_data, &script);

        let opts = LocalUpOptions {
            mode: LocalMode::Sim,
            state_dir: Some(state_dir.clone()),
            env_file: Some(env_file.clone()),
            bin_dir: Some(bin_dir),
            startup_timeout: Duration::from_secs(5),
            ..LocalUpOptions::default()
        };

        let stack = LocalStack::start(&opts).expect("start local stack with fake data service");
        let data_addr = stack.data_addr().expect("expected data_addr to be set");
        let data_url = stack.data_url().expect("expected data_url to be set");
        assert_eq!(data_url, data_addr.to_string());

        // Verify TCP listener is actually reachable while LocalStack is alive.
        assert!(
            std::net::TcpStream::connect_timeout(&data_addr, Duration::from_secs(1)).is_ok(),
            "expected fake data service to listen at {data_addr}"
        );

        // Verify --env-file contains both RVISOR_API_URL and RVISOR_DATA_URL.
        let env_text = fs::read_to_string(&env_file).expect("read env file");
        assert!(env_text.contains(&format!("RVISOR_API_URL={}", stack.api_url())));
        assert!(env_text.contains(&format!("RVISOR_DATA_URL={data_url}")));

        // Verify expected CLI flags passed to rvisor-infra-data.
        let argv_text = fs::read_to_string(&argv_file).expect("read argv file");
        let args: Vec<&str> = argv_text.lines().collect();
        assert!(args.windows(2).any(|w| w == ["--listen", "127.0.0.1:0"]));
        let expected_state = state_dir.join("data-state").display().to_string();
        let expected_addr_file = state_dir.join("data.addr").display().to_string();
        assert!(
            args.windows(2)
                .any(|w| w == ["--state-dir", expected_state.as_str()]),
            "args={args:?}"
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--addr-file", expected_addr_file.as_str()]),
            "args={args:?}"
        );

        // Dropping LocalStack kills and reaps the rvisor-infra-data child.
        drop(stack);
        assert!(
            std::net::TcpStream::connect_timeout(&data_addr, Duration::from_millis(200)).is_err(),
            "expected fake data service at {data_addr} to stop after LocalStack drop"
        );
    }

    #[test]
    fn format_pid_file_lines_renders_jsonl() {
        let rendered = format_pid_file_lines([
            ("rvisor-infra-scheduler", 101),
            ("rvisor-infra-api", 202),
            ("rvisor-worker-0", 303),
            ("rvisor-bench null-worker-1", 404),
        ]);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            vec![
                r#"{"name": "rvisor-infra-scheduler", "pid": 101}"#,
                r#"{"name": "rvisor-infra-api", "pid": 202}"#,
                r#"{"name": "rvisor-worker-0", "pid": 303}"#,
                r#"{"name": "rvisor-bench null-worker-1", "pid": 404}"#,
            ]
        );
        assert!(rendered.ends_with('\n'));
    }

    #[cfg(unix)]
    #[test]
    fn local_stack_writes_and_removes_pid_file() {
        let tmp = TempDirGuard::new("rvisor-pid-file-test").expect("temp dir");
        let bin_dir = tmp.path().join("bin");
        let state_dir = tmp.path().join("state");
        let pid_file = tmp.path().join("stack.pids");
        let child_pid_file = tmp.path().join("child.pid");
        fs::create_dir_all(&bin_dir).expect("create bin_dir");

        let fake_data = bin_dir.join("rvisor-infra-data");
        let script = format!(
            "#!/bin/sh\n\
             addr_file=\"\"\n\
             while [ \"$#\" -gt 0 ]; do\n\
               if [ \"$1\" = \"--addr-file\" ]; then\n\
                 addr_file=\"$2\"\n\
                 shift 2\n\
                 continue\n\
               fi\n\
               shift\n\
             done\n\
             exec python3 -c \"import os, socket, sys, time; open(sys.argv[2], 'w').write(str(os.getpid())); s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen(4); h, p = s.getsockname(); open(sys.argv[1], 'w').write(f'{{h}}:{{p}}\\n'); time.sleep(60)\" \"$addr_file\" \"{}\"\n",
            child_pid_file.display()
        );
        write_script(&fake_data, &script);

        let opts = LocalUpOptions {
            mode: LocalMode::Sim,
            state_dir: Some(state_dir),
            pid_file: Some(pid_file.clone()),
            bin_dir: Some(bin_dir),
            startup_timeout: Duration::from_secs(5),
            ..LocalUpOptions::default()
        };

        let mut stack = LocalStack::start(&opts).expect("start local stack with pid file");
        let expected_pid: u32 = fs::read_to_string(&child_pid_file)
            .expect("read child pid")
            .trim()
            .parse()
            .expect("parse child pid");
        let pid_text = fs::read_to_string(&pid_file).expect("read pid file");
        assert_eq!(
            pid_text,
            format!("{{\"name\": \"rvisor-infra-data\", \"pid\": {expected_pid}}}\n")
        );

        stack.stop();
        assert!(
            !pid_file.exists(),
            "expected pid file to be removed after stop"
        );
    }

    #[cfg(unix)]
    #[test]
    fn child_output_is_appended_to_the_log_directory() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDirGuard::new("rvisor-log-dir-test").expect("temp dir");
        let logs = tmp.path().join("logs");
        let read = |name: &str| fs::read(logs.join(name)).unwrap_or_default();
        let wait_for = |name: &str, want: &[u8]| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while read(name) != want && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(read(name), want, "{name}");
        };
        let spawn = |script: &str, label: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            ChildGuard::spawn(&mut cmd, label, Some(&logs)).expect("spawn")
        };

        let first = spawn("echo to-stdout; echo to-stderr >&2", "odd label:1");
        wait_for("odd-label-1.out", b"to-stdout\n");
        wait_for("odd-label-1.err", b"to-stderr\n");
        // The in-memory tail is filled just after the file, so it is waited for as well.
        let wait_tail = |tail: &dyn Fn() -> String, want: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while tail() != want && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(tail(), want);
        };
        wait_tail(&|| first.stdout_snapshot(), "to-stdout\n");
        wait_tail(&|| first.stderr_snapshot(), "to-stderr\n");
        for name in ["odd-label-1.out", "odd-label-1.err"] {
            let mode = fs::metadata(logs.join(name))
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }

        // A second process with the same name appends; bytes that are not UTF-8 reach the file as they are
        // and do not end the reading of what follows.
        let second = spawn(r"printf 'a\377b\nafter\n'", "odd label:1");
        wait_for("odd-label-1.out", b"to-stdout\na\xffb\nafter\n");
        wait_tail(&|| second.stdout_snapshot(), "a\u{fffd}b\nafter\n");

        let _dots = spawn("echo x", "..");
        wait_for("child.out", b"x\n");

        let not_a_dir = tmp.path().join("file");
        fs::write(&not_a_dir, "x").expect("write file");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "true"]);
        assert!(ChildGuard::spawn(&mut cmd, "child", Some(&not_a_dir)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn child_long_line_without_newline_is_written_in_full_and_tail_stays_bounded() {
        const ONE_MIB: usize = 1024 * 1024;
        let tmp = TempDirGuard::new("rvisor-log-dir-long-line").expect("temp dir");
        let logs = tmp.path().join("logs");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "dd if=/dev/zero bs=65536 count=16 2>/dev/null | tr '\\0' 'a'",
        ]);
        let mut child = ChildGuard::spawn(&mut cmd, "longline", Some(&logs)).expect("spawn");

        let out_path = logs.join("longline.out");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let exited = matches!(child.try_wait(), Ok(Some(_)));
            let size = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            if exited && size == ONE_MIB as u64 && !child.stdout_snapshot().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        let file_bytes = fs::read(&out_path).expect("read longline.out");
        assert_eq!(file_bytes.len(), ONE_MIB);
        assert!(file_bytes.iter().all(|&b| b == b'a'));

        let tail = child.stdout_snapshot();
        assert!(!tail.is_empty());
        assert!(
            tail.len() <= TAIL_MAX_BYTES,
            "tail exceeded bound: {} > {}",
            tail.len(),
            TAIL_MAX_BYTES
        );
        assert!(tail.bytes().all(|b| b == b'a'));

        // Verify a >64 KiB line without a newline reaches both file and tail before EOF.
        struct ChunkedReader {
            delivered: usize,
            total: usize,
            sink: Arc<Mutex<String>>,
            log_path: PathBuf,
            saw_mid_flush: bool,
        }
        impl Read for ChunkedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.delivered == DRAIN_CHUNK_BYTES {
                    let file_len = fs::metadata(&self.log_path).map(|m| m.len()).unwrap_or(0);
                    let tail_len = self.sink.lock().unwrap().len();
                    if file_len == DRAIN_CHUNK_BYTES as u64
                        && tail_len > 0
                        && tail_len <= TAIL_MAX_BYTES
                    {
                        self.saw_mid_flush = true;
                    }
                }
                if self.delivered >= self.total {
                    return Ok(0);
                }
                let n = buf.len().min(8 * 1024).min(self.total - self.delivered);
                buf[..n].fill(b'b');
                self.delivered += n;
                Ok(n)
            }
        }

        let stream_path = tmp.path().join("stream.out");
        let stream_file = fs::File::create(&stream_path).expect("create stream.out");
        let sink = Arc::new(Mutex::new(String::new()));
        let mut reader = ChunkedReader {
            delivered: 0,
            total: DRAIN_CHUNK_BYTES * 2,
            sink: Arc::clone(&sink),
            log_path: stream_path.clone(),
            saw_mid_flush: false,
        };
        drain_pipe(&mut reader, Arc::clone(&sink), Some(stream_file));
        assert!(
            reader.saw_mid_flush,
            "expected first 64 KiB chunk to flush to file and bounded tail before EOF"
        );
        assert_eq!(
            fs::read(&stream_path).expect("read stream.out").len(),
            DRAIN_CHUNK_BYTES * 2
        );
        let stream_tail = sink.lock().unwrap();
        assert!(!stream_tail.is_empty());
        assert!(stream_tail.len() <= TAIL_MAX_BYTES);
    }

    #[test]
    fn local_stack_refuses_a_log_dir_it_cannot_write_in_every_mode() {
        let tmp = TempDirGuard::new("rvisor-log-dir-modes").expect("temp dir");
        let not_a_dir = tmp.path().join("file");
        fs::write(&not_a_dir, "x").expect("write file");
        for mode in [LocalMode::Auto, LocalMode::Sim, LocalMode::Real] {
            let opts = LocalUpOptions {
                mode,
                bin_dir: Some(tmp.path().join("empty-bin")),
                log_dir: Some(not_a_dir.clone()),
                startup_timeout: Duration::from_secs(2),
                ..LocalUpOptions::default()
            };
            let err = match LocalStack::start(&opts) {
                Ok(_) => panic!("{mode:?}: started with a log directory that is a file"),
                Err(e) => e,
            };
            assert!(err.contains("log directory"), "{mode:?}: {err}");
        }
    }

    #[test]
    fn local_stack_writes_pid_before_env_and_leaves_another_stacks_pid_file() {
        let tmp = TempDirGuard::new("rvisor-pid-file-order").expect("temp dir");
        let other_pid = tmp.path().join("other.pids");
        let other_text = "{\"name\": \"old\", \"pid\": 99999}\n";
        fs::write(&other_pid, other_text).expect("write other pid file");

        // A start that fails may be a second invocation beside a live stack: the file stays.
        let fail_opts = LocalUpOptions {
            mode: LocalMode::Real,
            bin_dir: Some(tmp.path().join("empty-bin")),
            pid_file: Some(other_pid.clone()),
            startup_timeout: Duration::from_secs(1),
            ..LocalUpOptions::default()
        };
        assert!(LocalStack::start(&fail_opts).is_err());
        assert_eq!(
            fs::read_to_string(&other_pid).expect("read other pid file"),
            other_text
        );

        // If --pid-file write fails, --env-file must not have been written yet.
        // With a 248-byte filename write_file_atomic's `.name.tmp.<pid>.<seq>` exceeds
        // NAME_MAX (255) and fails deterministically.
        let env_file = tmp.path().join("stack.env");
        let long_pid = tmp.path().join("p".repeat(248));
        let order_opts = LocalUpOptions {
            mode: LocalMode::Sim,
            bin_dir: Some(tmp.path().join("empty-bin")),
            pid_file: Some(long_pid),
            env_file: Some(env_file.clone()),
            startup_timeout: Duration::from_secs(2),
            ..LocalUpOptions::default()
        };
        assert!(LocalStack::start(&order_opts).is_err());
        assert!(
            !env_file.exists(),
            "expected --pid-file to be written before --env-file"
        );

        // If --env-file write fails after --pid-file succeeds, PidFileGuard cleans up --pid-file.
        let blocker = tmp.path().join("not-a-dir");
        fs::write(&blocker, "x").expect("write blocker file");
        let cleanup_pid = tmp.path().join("cleanup.pids");
        let bad_env = blocker.join("stack.env");
        let cleanup_opts = LocalUpOptions {
            mode: LocalMode::Sim,
            bin_dir: Some(tmp.path().join("empty-bin")),
            pid_file: Some(cleanup_pid.clone()),
            env_file: Some(bad_env),
            startup_timeout: Duration::from_secs(2),
            ..LocalUpOptions::default()
        };
        assert!(LocalStack::start(&cleanup_opts).is_err());
        assert!(
            !cleanup_pid.exists(),
            "expected PidFileGuard to remove pid file when env_file write fails"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_stack_continues_when_data_binary_missing_or_skeleton() {
        // 1. Missing binary in bin_dir.
        let tmp_empty = TempDirGuard::new("rvisor-data-missing").expect("temp dir");
        let opts_missing = LocalUpOptions {
            mode: LocalMode::Sim,
            bin_dir: Some(tmp_empty.path().to_path_buf()),
            startup_timeout: Duration::from_secs(2),
            ..LocalUpOptions::default()
        };
        let stack_missing = LocalStack::start(&opts_missing).expect("start without data bin");
        assert!(stack_missing.data_addr().is_none());
        assert!(stack_missing.data_url().is_none());
        drop(stack_missing);

        // 2. Skeleton binary that exits 0 immediately without writing addr-file.
        let tmp_skel = TempDirGuard::new("rvisor-data-skel").expect("temp dir");
        let skel = tmp_skel.path().join("rvisor-infra-data");
        write_script(
            &skel,
            "#!/bin/sh\necho 'rvisor-infra-data skeleton' >&2\nexit 0\n",
        );

        let opts_skel = LocalUpOptions {
            mode: LocalMode::Sim,
            bin_dir: Some(tmp_skel.path().to_path_buf()),
            startup_timeout: Duration::from_secs(2),
            ..LocalUpOptions::default()
        };
        let stack_skel = LocalStack::start(&opts_skel).expect("start with skeleton data bin");
        assert!(stack_skel.data_addr().is_none());
        assert!(stack_skel.data_url().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn try_start_data_service_aborts_immediately_when_shutdown_already_set() {
        let tmp = TempDirGuard::new("rvisor-data-shutdown").expect("temp dir");
        let bin_dir = tmp.path().join("bin");
        let state_dir = tmp.path().join("state");
        let marker = tmp.path().join("spawned.marker");
        fs::create_dir_all(&bin_dir).expect("create bin_dir");

        let fake_data = bin_dir.join("rvisor-infra-data");
        write_script(
            &fake_data,
            &format!("#!/bin/sh\ntouch \"{}\"\nexit 0\n", marker.display()),
        );

        let opts = LocalUpOptions {
            mode: LocalMode::Sim,
            state_dir: Some(state_dir.clone()),
            bin_dir: Some(bin_dir),
            startup_timeout: Duration::from_secs(2),
            ..LocalUpOptions::default()
        };
        let shutdown = AtomicBool::new(true);
        let err = match try_start_data_service(&opts, &state_dir, Some(&shutdown)) {
            Err(e) => e,
            Ok(_) => panic!("expected immediate shutdown error"),
        };
        assert!(err.contains("shutdown"), "unexpected error: {err}");
        assert!(
            !state_dir.join("data-state").exists(),
            "data-state directory must not be created when shutdown is already set"
        );
        assert!(
            !marker.exists(),
            "rvisor-infra-data must not be spawned when shutdown is already set"
        );
    }

    #[test]
    fn client_addr_normalizes_unspecified_ips_to_loopback() {
        assert_eq!(
            client_addr_for_bind(SocketAddr::from(([0, 0, 0, 0], 8080))),
            SocketAddr::from(([127, 0, 0, 1], 8080))
        );
        assert_eq!(
            client_addr_for_bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 8080)),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8080)
        );
    }

    #[test]
    fn local_stack_rejects_invalid_worker_counts() {
        for bad in [0, MAX_LOCAL_WORKERS + 1, 99] {
            let opts = LocalUpOptions {
                mode: LocalMode::Sim,
                workers: bad,
                ..LocalUpOptions::default()
            };
            let err = LocalStack::start(&opts)
                .err()
                .expect("expected invalid workers error");
            assert!(err.contains("--workers"), "unexpected error: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn ephemeral_tunnel_key_is_mode_0600_and_fresh() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDirGuard::new("rvisor-peer-key-test").expect("temp dir");
        let path = tmp.path().join("tunnel.key");
        write_ephemeral_key_file(&path).expect("write peer key");

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let text = fs::read_to_string(&path).unwrap();
        let trimmed = text.trim();
        assert_eq!(trimmed.len(), 64);
        assert!(trimmed.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(text, format!("{trimmed}\n"));
        write_ephemeral_key_file(&path).unwrap();
        assert_ne!(text, fs::read_to_string(&path).unwrap());
    }

    fn cmd_args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_str().expect("utf-8 arg").to_owned())
            .collect()
    }

    #[test]
    fn edge_commands_share_key_and_use_reported_tunnel() {
        let key = Path::new("state/tunnel.key");
        let api = SocketAddr::from(([127, 0, 0, 1], 37001));
        let tunnel = SocketAddr::from(([127, 0, 0, 1], 37002));
        assert_eq!(
            cmd_args(&build_scheduler_command(
                Path::new("scheduler"),
                Path::new("state"),
                Path::new("addr"),
                Some(key)
            )),
            [
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "state",
                "--addr-file",
                "addr",
                "--tunnel-key-file",
                "state/tunnel.key"
            ]
        );
        let edge = build_edge_command(
            Path::new("edge"),
            api,
            "web",
            7,
            key,
            Path::new("state/edge.token"),
            "fd00:7276:3::4".parse().unwrap(),
        );
        assert_eq!(
            cmd_args(&edge),
            [
                "service-router",
                "--api",
                "127.0.0.1:37001",
                "--api-host-check",
                "--service-id",
                "web",
                "--tenant-id",
                "7",
                "--listen",
                "127.0.0.1:0",
                "--tun",
                "rvedge%d",
                "--tunnel-bind",
                "127.0.0.1:0",
                "--tunnel-key-file",
                "state/tunnel.key",
                "--region",
                "0",
                "--edge-ingress-addr",
                "fd00:7276:3::4",
                "--api-token-file",
                "state/edge.token"
            ]
        );
        for peer in [None, Some(tunnel)] {
            let mut cmd = build_worker_command(
                Path::new("worker"),
                Path::new("warden"),
                api,
                Path::new("blobs"),
                Path::new("journal"),
                None,
                None,
                None,
                None,
                &LocalUpOptions::default(),
            );
            if let Some(addr) = peer {
                add_worker_edge(&mut cmd, addr);
            }
            let mut expected = vec![
                "--control-plane",
                "127.0.0.1:37001",
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                "blobs",
                "--journal-dir",
                "journal",
                "--warden-bin",
                "warden",
                "--net",
                "--egress-uplink",
                "host",
            ];
            if peer.is_some() {
                expected.extend([
                    "--net-tunnel-bind",
                    "127.0.0.1:0",
                    "--net-edge",
                    "127.0.0.1:37002",
                ]);
            }
            assert_eq!(cmd_args(&cmd), expected);
        }
    }

    #[test]
    fn edge_refuses_docker_and_missing_effective_capability() {
        let opts = LocalUpOptions {
            edge: true,
            ..Default::default()
        };
        assert!(
            opts.validate_edge(true)
                .unwrap_err()
                .contains("macOS Docker")
        );
        for status in ["", "CapEff: broken", "CapPrm: 1000\nCapEff: 0"] {
            let err = check_edge_capability(status).unwrap_err();
            assert!(err.contains("CAP_NET_ADMIN") && err.contains("unshare -Urn"));
        }
        assert!(check_edge_capability("CapEff: 1000").is_ok());
    }

    #[test]
    fn edge_token_errors_omit_response_and_credential() {
        for reply in [
            "rvrt_secret",
            "HTTP/1.1 403 rvrt_secret\r\n\r\nrvrt_secret",
            "HTTP/1.1 201 Created\r\n\r\nrvrt_secret",
        ] {
            assert!(!parse_edge_token(reply).unwrap_err().contains("rvrt_secret"));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_reaps_edge_before_stack_is_dropped() {
        let mut stack = LocalStack::start(&LocalUpOptions {
            mode: LocalMode::Sim,
            ..Default::default()
        })
        .unwrap();
        let child =
            ChildGuard::spawn(Command::new("sleep").arg("60"), "rvisor-infra-edge", None).unwrap();
        let pid = child.pid().unwrap();
        stack.children.push(child);
        stack.stop();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn worker_command_defaults_to_net_with_host_egress_uplink() {
        let opts = LocalUpOptions::default();
        let cmd = build_worker_command(
            Path::new("/bin/rvisor-worker"),
            Path::new("/bin/rvisor-warden"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/blobs"),
            Path::new("/tmp/journal"),
            Some(Path::new("/tmp/peer.key")),
            None,
            None,
            None,
            &opts,
        );
        let args = cmd_args(&cmd);
        assert!(
            args.windows(3)
                .any(|w| w == ["--net", "--egress-uplink", "host"]),
            "expected default worker argv to include --net --egress-uplink host, got {args:?}"
        );
        assert!(!args.iter().any(|a| a == "--data-socket"));
        assert!(!args.iter().any(|a| a == "--data-worker-socket"));
        assert!(!args.iter().any(|a| a == "--net-tenant"));
        assert!(!args.iter().any(|a| a == "--net-egress-block"));
        assert!(!args.iter().any(|a| a == "--egress-uplink-allow"));
        assert!(!args.iter().any(|a| a == "--egress-uplink-deny"));
    }

    #[test]
    fn worker_command_forwards_direct_or_relay_data_socket_mutually_exclusively() {
        let opts = LocalUpOptions::default();

        let direct_cmd = build_worker_command(
            Path::new("/bin/rvisor-worker"),
            Path::new("/bin/rvisor-warden"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/blobs"),
            Path::new("/tmp/journal"),
            Some(Path::new("/tmp/peer.key")),
            Some(WorkerDataSocket::Direct(Path::new("/tmp/state/data.sock"))),
            None,
            None,
            &opts,
        );
        let direct_args = cmd_args(&direct_cmd);
        assert!(
            direct_args
                .windows(2)
                .any(|w| w == ["--data-socket", "/tmp/state/data.sock"]),
            "expected --data-socket /tmp/state/data.sock, got {direct_args:?}"
        );
        assert!(
            !direct_args.iter().any(|a| a == "--data-worker-socket"),
            "direct mode must not pass --data-worker-socket: {direct_args:?}"
        );

        let relay_cmd = build_worker_command(
            Path::new("/bin/rvisor-worker"),
            Path::new("/bin/rvisor-warden"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/blobs"),
            Path::new("/tmp/journal"),
            Some(Path::new("/tmp/peer.key")),
            Some(WorkerDataSocket::Relay(Path::new(
                "/tmp/state/data-worker.sock",
            ))),
            None,
            None,
            &opts,
        );
        let relay_args = cmd_args(&relay_cmd);
        assert!(
            relay_args
                .windows(2)
                .any(|w| w == ["--data-worker-socket", "/tmp/state/data-worker.sock"]),
            "expected --data-worker-socket /tmp/state/data-worker.sock, got {relay_args:?}"
        );
        assert!(
            !relay_args.iter().any(|a| a == "--data-socket"),
            "relay mode must not pass --data-socket: {relay_args:?}"
        );
    }

    #[test]
    fn data_relay_command_passes_personality_listen_and_data_addr() {
        let cmd = build_data_relay_command(
            Path::new("/bin/rvisor-worker"),
            Path::new("/tmp/state/data-worker.sock"),
            SocketAddr::from(([127, 0, 0, 1], 45123)),
        );
        assert_eq!(cmd.get_program(), Path::new("/bin/rvisor-worker"));
        let args = cmd_args(&cmd);
        assert_eq!(
            args,
            vec![
                "--personality",
                "data",
                "--listen",
                "unix:///tmp/state/data-worker.sock",
                "--data-addr",
                "127.0.0.1:45123",
            ]
        );
    }

    #[test]
    fn validate_rejects_data_relay_for_sim_and_null_worker() {
        let ok_real = LocalUpOptions {
            mode: LocalMode::Real,
            worker: WorkerKind::Warden,
            data_relay: true,
            ..LocalUpOptions::default()
        };
        assert!(ok_real.validate().is_ok());

        let ok_auto = LocalUpOptions {
            mode: LocalMode::Auto,
            worker: WorkerKind::Warden,
            data_relay: true,
            ..LocalUpOptions::default()
        };
        assert!(ok_auto.validate().is_ok());

        let bad_sim = LocalUpOptions {
            mode: LocalMode::Sim,
            data_relay: true,
            ..LocalUpOptions::default()
        };
        let err_sim = bad_sim.validate().expect_err("sim + data_relay must fail");
        assert!(
            err_sim.contains("--data-relay"),
            "unexpected error: {err_sim}"
        );

        let bad_null = LocalUpOptions {
            mode: LocalMode::Real,
            worker: WorkerKind::Null,
            data_relay: true,
            ..LocalUpOptions::default()
        };
        let err_null = bad_null
            .validate()
            .expect_err("null worker + data_relay must fail");
        assert!(
            err_null.contains("--data-relay"),
            "unexpected error: {err_null}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn try_start_data_service_removes_stale_data_addr_before_spawn() {
        let tmp = TempDirGuard::new("rvisor-data-stale-addr").expect("temp dir");
        let bin_dir = tmp.path().join("bin");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&bin_dir).expect("create bin_dir");
        fs::create_dir_all(&state_dir).expect("create state_dir");

        // Pre-populate a stale data.addr from a previous run.
        let stale_addr = state_dir.join("data.addr");
        fs::write(&stale_addr, "127.0.0.1:1\n").expect("write stale data.addr");

        // Skeleton binary exits immediately without writing a new data.addr.
        let fake_data = bin_dir.join("rvisor-infra-data");
        write_script(&fake_data, "#!/bin/sh\nexit 0\n");

        let opts = LocalUpOptions {
            mode: LocalMode::Sim,
            state_dir: Some(state_dir.clone()),
            bin_dir: Some(bin_dir),
            startup_timeout: Duration::from_secs(2),
            ..LocalUpOptions::default()
        };
        let started =
            try_start_data_service(&opts, &state_dir, None).expect("try_start_data_service");
        assert!(
            started.is_none(),
            "stale data.addr must not be read as a live data service address"
        );
        assert!(
            !stale_addr.exists(),
            "stale data.addr must be unlinked before spawning rvisor-infra-data"
        );
    }

    #[cfg(unix)]
    #[test]
    fn data_unix_bridge_forwards_bidirectional_bytes_and_cleans_up_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;

        // Spin up an ephemeral loopback TCP echo server.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind echo server");
        let upstream_addr = listener.local_addr().expect("echo addr");
        let echo_stop = Arc::new(AtomicBool::new(false));
        let echo_stop_bg = Arc::clone(&echo_stop);
        let echo_thread = thread::spawn(move || {
            for conn in listener.incoming() {
                if echo_stop_bg.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(mut stream) = conn {
                    thread::spawn(move || {
                        let mut buf = [0u8; 256];
                        while let Ok(n) = stream.read(&mut buf) {
                            if n == 0 {
                                break;
                            }
                            if stream.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    });
                }
            }
        });

        // 1. Standard short state_dir binds `<state_dir>/data.sock` with mode 0600.
        let tmp = TempDirGuard::new("rvisor-data-bridge-test").expect("temp dir");
        let bridge = DataUnixBridge::start(tmp.path(), upstream_addr).expect("start bridge");
        let sock_path = bridge.socket_path().to_path_buf();
        assert_eq!(sock_path, tmp.path().join("data.sock"));
        let mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut client = UnixStream::connect(&sock_path).expect("connect unix bridge");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        client.write_all(b"RVDT-ping-1").expect("write 1");
        let mut resp = [0u8; 11];
        client.read_exact(&mut resp).expect("read 1");
        assert_eq!(&resp, b"RVDT-ping-1");

        // Second concurrent connection also works cleanly.
        let mut client2 = UnixStream::connect(&sock_path).expect("connect unix bridge 2");
        client2
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout 2");
        client2.write_all(b"RVDT-ping-2").expect("write 2");
        let mut resp2 = [0u8; 11];
        client2.read_exact(&mut resp2).expect("read 2");
        assert_eq!(&resp2, b"RVDT-ping-2");

        // Dropping the bridge unlinks the socket even if a client is still open.
        drop(bridge);
        assert!(
            !sock_path.exists(),
            "expected bridge socket {} to be unlinked on drop",
            sock_path.display()
        );
        drop(client);
        drop(client2);

        // 2. Long state_dir (> 100 bytes) falls back to a short RAII temp dir cleanly.
        let deep_dir = tmp
            .path()
            .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .join("cccccccccccccccccccccccccccccccccccccccc");
        fs::create_dir_all(&deep_dir).expect("create deep dir");
        let long_bridge =
            DataUnixBridge::start(&deep_dir, upstream_addr).expect("start long-path bridge");
        let long_sock = long_bridge.socket_path().to_path_buf();
        assert!(
            long_sock.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES,
            "expected fallback socket path <= {MAX_UNIX_SOCKET_PATH_BYTES} bytes, got {}",
            long_sock.display()
        );
        let mut client3 = UnixStream::connect(&long_sock).expect("connect fallback unix bridge");
        client3
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout 3");
        client3.write_all(b"ok").expect("write 3");
        let mut resp3 = [0u8; 2];
        client3.read_exact(&mut resp3).expect("read 3");
        assert_eq!(&resp3, b"ok");
        drop(client3);
        let fallback_parent = long_sock.parent().unwrap().to_path_buf();
        drop(long_bridge);
        assert!(!long_sock.exists());
        assert!(!fallback_parent.exists());

        echo_stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(upstream_addr);
        let _ = echo_thread.join();
    }

    #[test]
    fn worker_command_no_net_omits_net_and_egress_uplink() {
        let opts = LocalUpOptions {
            net: false,
            ..LocalUpOptions::default()
        };
        assert!(opts.validate_net_options().is_ok());
        let cmd = build_worker_command(
            Path::new("/bin/rvisor-worker"),
            Path::new("/bin/rvisor-warden"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/blobs"),
            Path::new("/tmp/journal"),
            None,
            None,
            None,
            Some("local-worker-0"),
            &opts,
        );
        let args = cmd_args(&cmd);
        assert!(!args.iter().any(|a| a == "--net"), "args={args:?}");
        assert!(
            !args.iter().any(|a| a.starts_with("--egress-uplink")),
            "args={args:?}"
        );
        assert!(
            !args.iter().any(|a| a.starts_with("--net-")),
            "args={args:?}"
        );
    }

    #[test]
    fn worker_command_egress_uplink_none_passes_net_and_none() {
        let opts = LocalUpOptions {
            egress_uplink: Some(EgressUplinkMode::None),
            ..LocalUpOptions::default()
        };
        assert!(opts.validate_net_options().is_ok());
        let cmd = build_worker_command(
            Path::new("/bin/rvisor-worker"),
            Path::new("/bin/rvisor-warden"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/blobs"),
            Path::new("/tmp/journal"),
            None,
            None,
            None,
            None,
            &opts,
        );
        let args = cmd_args(&cmd);
        assert!(
            args.windows(3)
                .any(|w| w == ["--net", "--egress-uplink", "none"]),
            "expected --net --egress-uplink none, got {args:?}"
        );
    }

    #[test]
    fn worker_command_forwards_repeatable_net_flags_in_order() {
        let opts = LocalUpOptions {
            net: true,
            egress_uplink: Some(EgressUplinkMode::Host),
            net_tenant: Some(42),
            net_egress_blocks: vec![
                "198.51.100.1:40000:64".to_owned(),
                "198.51.100.2:41000:32".to_owned(),
            ],
            egress_uplink_allow: vec!["10.0.0.0/8".to_owned(), "2001:db8::/32".to_owned()],
            egress_uplink_deny: vec!["169.254.169.254/32".to_owned(), "100.64.0.0/10".to_owned()],
            ..LocalUpOptions::default()
        };
        assert!(opts.validate_net_options().is_ok());
        let cmd = build_worker_command(
            Path::new("/bin/rvisor-worker"),
            Path::new("/bin/rvisor-warden"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/blobs"),
            Path::new("/tmp/journal"),
            None,
            None,
            None,
            None,
            &opts,
        );
        let args = cmd_args(&cmd);
        let net_idx = args
            .iter()
            .position(|a| a == "--net")
            .expect("--net present");
        assert_eq!(
            &args[net_idx..],
            &[
                "--net",
                "--egress-uplink",
                "host",
                "--net-tenant",
                "42",
                "--net-egress-block",
                "198.51.100.1:40000:64",
                "--net-egress-block",
                "198.51.100.2:41000:32",
                "--egress-uplink-allow",
                "10.0.0.0/8",
                "--egress-uplink-allow",
                "2001:db8::/32",
                "--egress-uplink-deny",
                "169.254.169.254/32",
                "--egress-uplink-deny",
                "100.64.0.0/10",
            ]
        );
    }

    #[test]
    fn validate_net_options_accepts_defaults_for_sim_and_null_and_rejects_invalid() {
        let sim_default = LocalUpOptions {
            mode: LocalMode::Sim,
            ..LocalUpOptions::default()
        };
        assert!(sim_default.validate_net_options().is_ok());

        let null_default = LocalUpOptions {
            mode: LocalMode::Real,
            worker: WorkerKind::Null,
            ..LocalUpOptions::default()
        };
        assert!(null_default.validate_net_options().is_ok());

        let bad_no_net_host = LocalUpOptions {
            net: false,
            egress_uplink: Some(EgressUplinkMode::Host),
            ..LocalUpOptions::default()
        };
        assert!(bad_no_net_host.validate_net_options().is_err());

        let bad_none_allow = LocalUpOptions {
            egress_uplink: Some(EgressUplinkMode::None),
            egress_uplink_allow: vec!["1.2.3.4/32".to_owned()],
            ..LocalUpOptions::default()
        };
        assert!(bad_none_allow.validate_net_options().is_err());

        let bad_null_uplink = LocalUpOptions {
            worker: WorkerKind::Null,
            egress_uplink: Some(EgressUplinkMode::Host),
            ..LocalUpOptions::default()
        };
        assert!(bad_null_uplink.validate_net_options().is_err());
    }

    #[test]
    fn api_command_passes_blob_dir_and_ubuntu_image_alias_when_shell_seeded() {
        let opts = LocalUpOptions::default();
        let shell_guest = LocalShellGuest {
            spec_digest: [0x11; 32],
            image_id: [0xab; 33],
        };
        let cmd = build_api_command(
            Path::new("/bin/rvisor-infra-api"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/api-state"),
            Path::new("/tmp/api.addr"),
            Some(Path::new("/tmp/peer.key")),
            Some(Path::new("/tmp/blobs")),
            Some(&shell_guest),
            &opts,
        );
        let args = cmd_args(&cmd);
        assert!(
            args.windows(2).any(|w| w == ["--blob-dir", "/tmp/blobs"]),
            "expected --blob-dir /tmp/blobs in args={args:?}"
        );
        let expected_alias = format!("ubuntu={}", hex_encode(&shell_guest.image_id));
        assert!(
            args.windows(2)
                .any(|w| w == ["--image-alias", expected_alias.as_str()]),
            "expected --image-alias {expected_alias} in args={args:?}"
        );
    }

    #[test]
    fn api_command_passes_blob_dir_without_alias_when_shell_absent_and_omits_both_for_null() {
        let opts = LocalUpOptions::default();

        let with_blob_only = build_api_command(
            Path::new("/bin/rvisor-infra-api"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/api-state"),
            Path::new("/tmp/api.addr"),
            None,
            Some(Path::new("/tmp/blobs")),
            None,
            &opts,
        );
        let args = cmd_args(&with_blob_only);
        assert!(
            args.windows(2).any(|w| w == ["--blob-dir", "/tmp/blobs"]),
            "expected --blob-dir /tmp/blobs in args={args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "--image-alias"),
            "unexpected --image-alias in args={args:?}"
        );

        let shell_guest = LocalShellGuest {
            spec_digest: [0x22; 32],
            image_id: [0xcd; 33],
        };
        let without_blob = build_api_command(
            Path::new("/bin/rvisor-infra-api"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/api-state"),
            Path::new("/tmp/api.addr"),
            None,
            None,
            Some(&shell_guest),
            &opts,
        );
        let null_args = cmd_args(&without_blob);
        assert!(
            !null_args.iter().any(|a| a == "--blob-dir"),
            "unexpected --blob-dir in args={null_args:?}"
        );
        assert!(
            !null_args.iter().any(|a| a == "--image-alias"),
            "unexpected --image-alias in args={null_args:?}"
        );
    }

    #[test]
    fn seed_ubuntu_shell_blob_sets_tty_true() {
        let tmp = TempDirGuard::new("rvisor-ubuntu-tty").expect("tempdir");
        let blob_dir = tmp.path().join("blobs");
        let tar_path = tmp.path().join("ubuntu-base.tar");

        // Minimal ustar archive with /bin/bash.
        let payload = b"#!/bin/sh\n";
        let mut tar = Vec::new();
        let make_header = |name: &[u8], mode: u32, size: usize, typeflag: u8| {
            let mut h = [0u8; 512];
            h[..name.len()].copy_from_slice(name);
            let write_octal = |dst: &mut [u8], val: u64| {
                let width = dst.len() - 1;
                let s = format!("{val:0width$o}\0");
                dst.copy_from_slice(s.as_bytes());
            };
            write_octal(&mut h[100..108], mode as u64);
            write_octal(&mut h[108..116], 0);
            write_octal(&mut h[116..124], 0);
            write_octal(&mut h[124..136], size as u64);
            write_octal(&mut h[136..148], 1_700_000_000);
            h[148..156].fill(b' ');
            h[156] = typeflag;
            h[257..263].copy_from_slice(b"ustar\0");
            h[263..265].copy_from_slice(b"00");
            let sum: u32 = h.iter().map(|&b| b as u32).sum();
            let cksum = format!("{sum:06o}\0 ");
            h[148..156].copy_from_slice(cksum.as_bytes());
            h
        };
        tar.extend_from_slice(&make_header(b"bin/", 0o755, 0, b'5'));
        tar.extend_from_slice(&make_header(b"bin/bash", 0o755, payload.len(), b'0'));
        tar.extend_from_slice(payload);
        let pad = (512 - (payload.len() % 512)) % 512;
        tar.resize(tar.len() + pad + 1024, 0);
        fs::write(&tar_path, tar).expect("write tar");

        let seeded = seed_ubuntu_shell_blob(&blob_dir, &tar_path).expect("seed ubuntu shell");
        let store = LocalDirStore::open(&blob_dir).expect("open blob store");
        let spec_id = rvisor_blob::BlobId::new(
            rvisor_blob::BlobTag::new(
                rvisor_blob::HashAlgorithm::Sha256Leaf,
                rvisor_blob::BlobClass::Index,
            ),
            seeded.spec_digest,
        );
        let spec = store
            .get_cold_boot_spec(&spec_id)
            .expect("read cold boot spec");
        assert!(spec.tty, "seed_ubuntu_shell_blob must set tty: true");
        assert_eq!(spec.argv, vec!["/bin/bash".to_owned()]);
    }

    #[test]
    fn validate_vivid_rejects_sim_null_docker_and_invalid_upper_mib() {
        let ok_real = LocalUpOptions {
            mode: LocalMode::Real,
            worker: WorkerKind::Warden,
            vivid: true,
            vivid_upper_mib: Some(128),
            ..LocalUpOptions::default()
        };
        assert!(ok_real.validate_vivid(false).is_ok());

        let docker_err = ok_real
            .validate_vivid(true)
            .expect_err("macOS Docker delegation must reject --vivid");
        assert!(docker_err.contains("macOS Docker") && docker_err.contains("KVM"));

        for bad in [
            LocalUpOptions {
                mode: LocalMode::Sim,
                vivid: true,
                ..LocalUpOptions::default()
            },
            LocalUpOptions {
                mode: LocalMode::Real,
                worker: WorkerKind::Null,
                vivid: true,
                ..LocalUpOptions::default()
            },
            LocalUpOptions {
                mode: LocalMode::Sim,
                vivid_fixture: Some(PathBuf::from("/tmp/vivid")),
                ..LocalUpOptions::default()
            },
            LocalUpOptions {
                mode: LocalMode::Real,
                worker: WorkerKind::Null,
                vivid_monitor_bin: Some(PathBuf::from("/tmp/monitor")),
                ..LocalUpOptions::default()
            },
            LocalUpOptions {
                mode: LocalMode::Sim,
                vivid_upper_mib: Some(64),
                ..LocalUpOptions::default()
            },
        ] {
            let err = bad
                .validate_vivid(false)
                .expect_err("vivid must fail in sim/null");
            assert!(err.contains("--vivid"), "unexpected err: {err}");
        }

        for bad_mib in [0, 1, MAX_VIVID_UPPER_MIB + 1] {
            let err = LocalUpOptions::validate_vivid_upper_mib(bad_mib)
                .expect_err("invalid upper_mib must fail");
            assert!(
                err.contains("--vivid-upper-mib"),
                "unexpected err for {bad_mib}: {err}"
            );
        }
    }

    #[test]
    fn resolve_vivid_wiring_overlay_mode_prefers_initrd_and_omits_root_disk() {
        let tmp = TempDirGuard::new("rvisor-vivid-overlay").expect("tempdir");
        let monitor = tmp.path().join("rvisor-vivid-monitor");
        fs::write(&monitor, b"monitor").expect("write monitor");
        let fixture_dir = tmp.path().join("fixture");
        fs::create_dir_all(&fixture_dir).expect("create fixture dir");
        let kernel = fixture_dir.join(VIVID_KERNEL_NAME);
        let initrd = fixture_dir.join("initrd.cpio");
        let rootfs = fixture_dir.join("rootfs.ext4");
        fs::write(&kernel, b"kernel").expect("write kernel");
        fs::write(&initrd, b"initrd").expect("write initrd");
        fs::write(&rootfs, b"rootfs").expect("write rootfs");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).expect("create state dir");

        let opts = LocalUpOptions {
            mode: LocalMode::Real,
            worker: WorkerKind::Warden,
            vivid: true,
            vivid_fixture: Some(fixture_dir.clone()),
            vivid_monitor_bin: Some(monitor.clone()),
            vivid_upper_mib: Some(128),
            ..LocalUpOptions::default()
        };
        let wiring = resolve_vivid_wiring(&opts, Path::new("/bin/rvisor-worker"), &state_dir)
            .expect("resolve overlay wiring");
        let cache_dir = state_dir.join("vivid-cache");
        assert!(cache_dir.is_dir(), "vivid-cache dir must be created");
        assert_eq!(wiring.cache_dir, cache_dir);
        assert_eq!(wiring.initrd, initrd);
        assert_eq!(wiring.upper_mib, Some(128));

        let cmd = build_worker_command(
            Path::new("/bin/rvisor-worker"),
            Path::new("/bin/rvisor-warden"),
            SocketAddr::from(([127, 0, 0, 1], 7000)),
            Path::new("/tmp/blobs"),
            Path::new("/tmp/journal"),
            None,
            None,
            Some(&wiring),
            None,
            &opts,
        );
        let args = cmd_args(&cmd);
        let monitor_str = monitor.display().to_string();
        let cache_str = cache_dir.display().to_string();
        let initrd_str = initrd.display().to_string();
        let kernel_arg = format!("--vivid-monitor-arg=--kernel={}", kernel.display());
        assert!(
            args.windows(2)
                .any(|w| w == ["--vivid-monitor-bin", monitor_str.as_str()]),
            "missing --vivid-monitor-bin in {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--vivid-cache-dir", cache_str.as_str()]),
            "missing --vivid-cache-dir in {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--vivid-initrd", initrd_str.as_str()]),
            "missing --vivid-initrd in {args:?}"
        );
        assert!(
            args.iter().any(|a| a == &kernel_arg),
            "missing {kernel_arg} in {args:?}"
        );
        assert!(
            args.windows(2).any(|w| w == ["--vivid-upper-mib", "128"]),
            "missing --vivid-upper-mib 128 in {args:?}"
        );
        assert!(
            !args.iter().any(|a| a.contains("--root-disk")),
            "overlay mode must never pass --root-disk: {args:?}"
        );
    }

    #[test]
    fn resolve_vivid_wiring_errors_on_missing_kernel_or_initrd() {
        let tmp = TempDirGuard::new("rvisor-vivid-missing").expect("tempdir");
        let monitor = tmp.path().join("rvisor-vivid-monitor");
        fs::write(&monitor, b"monitor").expect("write monitor");
        let fixture_dir = tmp.path().join("fixture");
        fs::create_dir_all(&fixture_dir).expect("create fixture dir");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).expect("create state dir");

        let opts = LocalUpOptions {
            mode: LocalMode::Real,
            worker: WorkerKind::Warden,
            vivid: true,
            vivid_fixture: Some(fixture_dir.clone()),
            vivid_monitor_bin: Some(monitor.clone()),
            ..LocalUpOptions::default()
        };

        // Missing kernel.
        let err_kernel = resolve_vivid_wiring(&opts, Path::new("/bin/rvisor-worker"), &state_dir)
            .expect_err("missing kernel must fail");
        assert!(
            err_kernel.contains(VIVID_KERNEL_NAME),
            "unexpected err: {err_kernel}"
        );

        // Kernel present (even with rootfs.ext4), but initrd.cpio absent: must fail cleanly
        // because rvisor-worker rejects shared --root-disk.
        fs::write(fixture_dir.join(VIVID_KERNEL_NAME), b"kernel").expect("write kernel");
        fs::write(fixture_dir.join("rootfs.ext4"), b"rootfs").expect("write rootfs");
        let err_initrd = resolve_vivid_wiring(&opts, Path::new("/bin/rvisor-worker"), &state_dir)
            .expect_err("missing initrd.cpio must fail");
        assert!(
            err_initrd.contains("initrd.cpio"),
            "unexpected err: {err_initrd}"
        );
    }

    #[test]
    fn write_env_file_emits_vivid_vars_when_active() {
        let tmp = TempDirGuard::new("rvisor-vivid-env").expect("tempdir");
        let env_path = tmp.path().join("stack.env");
        let mut stack = LocalStack::start(&LocalUpOptions {
            mode: LocalMode::Sim,
            ..LocalUpOptions::default()
        })
        .expect("start sim stack");
        stack.vivid = Some(VividWorkerWiring {
            monitor_bin: PathBuf::from("/bin/rvisor-vivid-monitor"),
            kernel: PathBuf::from("/fixtures/vmlinux"),
            cache_dir: PathBuf::from("/state/vivid-cache"),
            initrd: PathBuf::from("/fixtures/initrd.cpio"),
            upper_mib: Some(128),
        });
        write_env_file(&env_path, &stack, None).expect("write env file");
        let content = fs::read_to_string(&env_path).expect("read env file");
        assert!(
            content.contains("RVISOR_VIVID_ENABLED=1\n"),
            "missing RVISOR_VIVID_ENABLED=1 in:\n{content}"
        );
        assert!(
            content.contains("RVISOR_VIVID_MODE=overlay\n"),
            "missing RVISOR_VIVID_MODE=overlay in:\n{content}"
        );
    }
}
