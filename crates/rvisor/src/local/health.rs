use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_sdk::{Client, ClientConfig};

use super::process::ChildGuard;

pub(super) fn wait_for_unix_socket(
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
pub(super) fn wait_for_unix_socket(
    _socket_path: &Path,
    _child: &mut ChildGuard,
    _label: &str,
    _timeout: Duration,
    _shutdown: Option<&AtomicBool>,
) -> Result<(), String> {
    Err("Unix domain sockets are unsupported on this platform".to_owned())
}

pub(super) fn wait_for_addr_or_stdout(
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
pub(super) fn wait_for_rpc_listen(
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

pub(super) fn wait_for_health(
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
            && (min_workers == 0
                || client
                    .admin()
                    .list_workers()
                    .is_ok_and(|w| w.len() >= min_workers))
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

pub(super) fn find_workspace_root() -> Option<PathBuf> {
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

pub(super) fn client_addr_for_bind(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        match addr.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port()),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port()),
        }
    } else {
        addr
    }
}

pub(super) fn write_file_atomic(path: &Path, content: &str) -> Result<(), String> {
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
