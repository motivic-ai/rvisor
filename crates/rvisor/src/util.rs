//! Shared internal helpers for `rvisor` (signal handling, bind-address normalization,
//! and mode-`0600` atomic file writes over `rvisor_common::fs`).

use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Install process-wide Unix `SIGTERM` and `SIGINT` handlers that set the returned
/// flag to `true`, allowing `rvisor` servers and local stacks to exit cleanly.
pub(crate) fn install_termination_flag() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    {
        let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&flag));
        let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&flag));
    }
    flag
}

/// Map an unspecified bind address (`0.0.0.0` or `::`) to loopback (`127.0.0.1` or `::1`)
/// for local client connections, leaving explicit addresses unchanged.
pub(crate) fn connect_addr_for_bind(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        match addr.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port()),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port()),
        }
    } else {
        addr
    }
}

/// Atomically write `content` to `path`, creating parent directories as needed and
/// restricting permissions to `0o600` on Unix.
pub(crate) fn write_file_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory `{}`: {e}", parent.display()))?;
    }
    rvisor_common::fs::atomic_write_file(path, content.as_bytes())
        .map_err(|e| format!("failed to write `{}`: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("failed to set permissions on `{}`: {e}", path.display()))?;
    }
    Ok(())
}
