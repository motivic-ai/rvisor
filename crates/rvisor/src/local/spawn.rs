use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::hex_encode;

use crate::json::parse_json;

use super::config::{EgressUplinkMode, LocalUpOptions};
use super::fixtures::{LocalShellGuest, VividWorkerWiring};
use super::health::{
    client_addr_for_bind, find_binary, wait_for_addr_or_stdout, write_file_atomic,
};
use super::process::{ChildGuard, open_child_logs};
use super::stack::RealParts;

pub(super) fn build_scheduler_command(
    sched_bin: &Path,
    sched_state: &Path,
    sched_addr_file: &Path,
    tunnel_key: Option<&Path>,
    data_addr: Option<SocketAddr>,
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
    if let Some(addr) = data_addr {
        cmd.arg("--data-addr").arg(addr.to_string());
    }
    cmd
}

/// Build the `rvisor-infra-api` command for `--mode real`.
///
/// When `data_addr` is `Some`, passes `--data-addr` for durable `ControlStore` and function
/// pools. When `enroll_addr_file` is `Some`, binds a loopback enrollment listener via
/// `--enroll-listen 127.0.0.1:0 --enroll-addr-file <path> --enroll-scheduler-addr <sched_addr>`.
/// When a real worker blob store is initialized, passes `--blob-dir` so inline-spec creates
/// (`rvisor shell --image <alias|id>`) work out of the box, and when `--shell` seeded the
/// Ubuntu rootfs, registers `--image-alias ubuntu=<image_id>`.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_api_command(
    api_bin: &Path,
    sched_addr: SocketAddr,
    api_state: &Path,
    api_addr_file: &Path,
    api_internal_addr_file: &Path,
    enroll_addr_file: Option<&Path>,
    data_addr: Option<SocketAddr>,
    peer_key_file: Option<&Path>,
    blob_dir: Option<&Path>,
    shell_guest: Option<&LocalShellGuest>,
    opts: &LocalUpOptions,
) -> Command {
    let mut api_cmd = Command::new(api_bin);
    api_cmd
        .arg("--listen")
        .arg(SocketAddr::new(opts.bind_host, opts.port).to_string())
        .arg("--internal-listen")
        .arg("127.0.0.1:0")
        .arg("--internal-addr-file")
        .arg(api_internal_addr_file)
        .arg("--scheduler")
        .arg(sched_addr.to_string())
        .arg("--state-dir")
        .arg(api_state)
        .arg("--addr-file")
        .arg(api_addr_file)
        .arg("--rpc-listen")
        .arg(SocketAddr::new(opts.bind_host, 0).to_string());
    api_cmd.env_remove("RVISOR_API_KEY");
    if let Some(addr) = data_addr {
        api_cmd.arg("--data-addr").arg(addr.to_string());
    }
    if let Some(enroll_file) = enroll_addr_file {
        api_cmd
            .arg("--enroll-listen")
            .arg("127.0.0.1:0")
            .arg("--enroll-addr-file")
            .arg(enroll_file)
            .arg("--enroll-scheduler-addr")
            .arg(sched_addr.to_string());
    }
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

/// Pager Unix socket paths passed to `rvisor-worker` (`--pager-socket` and `--pager-admin-socket`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WorkerPagerSockets<'a> {
    pub socket: &'a Path,
    pub admin_socket: &'a Path,
}

/// Build the `rvisor-worker --personality pager` daemon command backed by `store_dir`.
pub fn build_pager_command(
    worker_bin: &Path,
    cache_dir: &Path,
    store_dir: &Path,
    socket_path: &Path,
    admin_socket_path: &Path,
) -> Command {
    let mut cmd = Command::new(worker_bin);
    cmd.arg("--personality")
        .arg("pager")
        .arg("--cache-dir")
        .arg(cache_dir)
        .arg("--store-dir")
        .arg(store_dir)
        .arg("--socket")
        .arg(socket_path)
        .arg("--admin-socket")
        .arg(admin_socket_path);
    cmd
}

/// Build the `rvisor-worker` command for `--worker real` (`WorkerKind::Warden`).
///
/// By default (`opts.net == true`), passes `--net` and `--egress-uplink host` (or `none` if
/// overridden), plus any `--net-tenant`, `--net-egress-block`, `--egress-uplink-allow`, and
/// `--egress-uplink-deny` flags. When `data_socket` is `Some`, passes either `--data-socket <path>`
/// (`WorkerDataSocket::Direct`) or `--data-worker-socket <path>` (`WorkerDataSocket::Relay`)
/// so spawned sandboxes receive `/run/rvisor/data`. When `secrets_seal_key_file` is `Some`,
/// passes `--secrets-seal-key-file <path>`, and when `pager_sockets` is `Some`, passes
/// `--pager-socket <path> --pager-admin-socket <admin_path>`.
#[allow(clippy::too_many_arguments)]
pub fn build_worker_command(
    worker_bin: &Path,
    warden_bin: &Path,
    sched_addr: SocketAddr,
    blob_dir: &Path,
    journal_dir: &Path,
    peer_key_file: Option<&Path>,
    secrets_seal_key_file: Option<&Path>,
    pager_sockets: Option<WorkerPagerSockets<'_>>,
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
    if let Some(seal_key) = secrets_seal_key_file {
        cmd.arg("--secrets-seal-key-file").arg(seal_key);
    }
    if let Some(pager) = pager_sockets {
        cmd.arg("--pager-socket")
            .arg(pager.socket)
            .arg("--pager-admin-socket")
            .arg(pager.admin_socket);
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

pub(super) fn add_worker_edge(cmd: &mut Command, tunnel: SocketAddr) {
    cmd.args(["--net-tunnel-bind", "127.0.0.1:0", "--net-edge"])
        .arg(tunnel.to_string());
}

impl RealParts {
    pub(super) fn rpc_url(&self) -> Option<String> {
        self.rpc_addr.map(|a| format!("rvrp://{a}"))
    }
}

pub(super) struct LocalEdge {
    pub(super) listen: SocketAddr,
    pub(super) tunnel: SocketAddr,
    pub(super) service_id: String,
    pub(super) device: String,
}

impl LocalEdge {
    pub(super) fn summary(&self) -> String {
        format!(
            "edge listen={} service_id={} tun={}\n",
            self.listen, self.service_id, self.device
        )
    }

    pub(super) fn env_lines(&self) -> String {
        format!(
            "RVISOR_EDGE_URL=http://{}\nRVISOR_EDGE_SERVICE_ID={}\nRVISOR_EDGE_TUN={}\n",
            self.listen, self.service_id, self.device
        )
    }
}

pub(super) fn check_edge_capability(status: &str) -> Result<(), String> {
    let effective = status
        .lines()
        .find_map(|line| u64::from_str_radix(line.strip_prefix("CapEff:")?.trim(), 16).ok())
        .unwrap_or(0);
    if effective & (1 << 12) == 0 {
        return Err("`--edge` requires Linux CAP_NET_ADMIN; run as root or inside unshare -Urn with loopback up".into());
    }
    Ok(())
}

pub(super) fn edge_start_tick(
    shutdown: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<(), String> {
    if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
        return Err("interrupted by shutdown signal while starting `rvisor-infra-edge`".into());
    }
    if Instant::now() >= deadline {
        return Err("timed out starting `rvisor-infra-edge`".into());
    }
    thread::sleep(Duration::from_millis(10));
    Ok(())
}

pub(super) fn issue_edge_token(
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
    let service_seg = rvisor_sdk::validate_path_segment(service, "service")
        .map_err(|e| format!("invalid edge service name `{service}`: {e}"))?;
    let body = format!(r#"{{"tenant_id":{tenant}}}"#);
    let request = format!(
        "POST /internal/v1/services/{service_seg}/router-tokens HTTP/1.1\r\nHost: {api}\r\nAuthorization: Bearer {admin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );

    const STEP: Duration = Duration::from_millis(100);
    let mut stream = loop {
        if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err("interrupted by shutdown signal while requesting edge credential".into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out connecting to API for scoped edge credential".into());
        }
        match TcpStream::connect_timeout(&api, remaining.min(STEP)) {
            Ok(s) => break s,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::ConnectionRefused
                ) =>
            {
                edge_start_tick(shutdown, deadline)?;
            }
            Err(e) => return Err(format!("request scoped edge credential: {e}")),
        }
    };

    let _ = stream.set_read_timeout(Some(STEP));
    let _ = stream.set_write_timeout(Some(STEP));
    let req_bytes = request.as_bytes();
    let mut written = 0usize;
    while written < req_bytes.len() {
        if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err("interrupted by shutdown signal while requesting edge credential".into());
        }
        if Instant::now() >= deadline {
            return Err("timed out writing scoped edge credential request".into());
        }
        match stream.write(&req_bytes[written..]) {
            Ok(0) => return Err("request scoped edge credential: connection closed".into()),
            Ok(n) => written += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(format!("request scoped edge credential: {e}")),
        }
    }

    let mut reply_buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while reply_buf.len() < 65_536 {
        if shutdown.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err("interrupted by shutdown signal while requesting edge credential".into());
        }
        if Instant::now() >= deadline {
            return Err("timed out reading scoped edge credential response".into());
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(65_536 - reply_buf.len());
                reply_buf.extend_from_slice(&chunk[..take]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(format!("request scoped edge credential: {e}")),
        }
    }
    let reply = String::from_utf8(reply_buf)
        .map_err(|_| "invalid UTF-8 in router token response".to_owned())?;
    parse_edge_token(&reply)
}

pub(super) fn parse_edge_token(reply: &str) -> Result<String, String> {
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
    parse_json(body)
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

pub(super) fn build_edge_command(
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

pub(super) fn start_edge(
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

pub(super) enum WorkerBins {
    Warden {
        worker_bin: PathBuf,
        warden_bin: PathBuf,
    },
    Null {
        bench_bin: PathBuf,
    },
}

pub(super) fn try_start_data_service(
    opts: &LocalUpOptions,
    state_dir: &Path,
    shutdown: Option<&AtomicBool>,
) -> Result<Option<(SocketAddr, ChildGuard)>, String> {
    start_data_service(opts, state_dir, shutdown, false)
}

pub(super) fn start_data_service(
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
