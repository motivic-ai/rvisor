//! Off-the-shelf HAProxy yardstick comparator launched via Docker (`haproxy:2.8-alpine`)
//! with `--network host`, single-thread pinning (`nbthread 1`), dynamic ephemeral ports,
//! unique per-run temp dirs, and RAII container/file cleanup on Drop.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::tls::{BENCH_SNI_HOST, TlsMaterial};

const HAPROXY_IMAGE: &str = "haproxy:2.8-alpine";
static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// HAProxy operating mode for yardstick comparison.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HaproxyMode {
    /// TCP SNI pass-through with PROXY protocol v2 (`send-proxy-v2`), comparable to Candidate (a).
    TcpSniPassthrough,
    /// L7 TLS 1.3 + HTTP/2 reverse proxy (`alpn h2`, `proto h2`, `option forwardfor`), comparable to Candidate (b).
    L7TlsH2,
}

/// Probe whether `docker` + `haproxy:2.8-alpine` is runnable, returning the exact `haproxy -v` headline.
pub fn probe_haproxy_version() -> Result<String, String> {
    let out = Command::new("docker")
        .args(["run", "--rm", HAPROXY_IMAGE, "haproxy", "-v"])
        .output()
        .map_err(|e| format!("failed to execute docker: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "docker haproxy probe failed (exit {:?}): {}",
            out.status.code(),
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first_line = stdout
        .lines()
        .next()
        .unwrap_or("HAProxy (unknown version)")
        .trim()
        .to_owned();
    Ok(first_line)
}

/// Running HAProxy Docker container cleaned up deterministically on Drop.
pub struct HaproxyInstance {
    listen_addr: SocketAddr,
    container_name: String,
    temp_dir: PathBuf,
    child: Option<Child>,
}

impl HaproxyInstance {
    /// Start an HAProxy comparator container in `mode` forwarding to `backends`.
    pub fn start(
        mode: HaproxyMode,
        backends: &[SocketAddr],
        tls: &TlsMaterial,
    ) -> Result<Self, String> {
        let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let container_name = format!("rvisor-bench-haproxy-{pid}-{seq}");
        let temp_dir = std::env::temp_dir().join(format!("rvisor-haproxy-bench-{pid}-{seq}"));
        fs::create_dir_all(&temp_dir).map_err(|e| format!("create temp dir: {e}"))?;
        let _ = fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o755));

        let listen_addr =
            pick_ephemeral_loopback_addr().map_err(|e| format!("allocate ephemeral port: {e}"))?;

        let cert_path = temp_dir.join("cert.pem");
        fs::write(&cert_path, &tls.combined_pem).map_err(|e| format!("write cert.pem: {e}"))?;
        let _ = fs::set_permissions(&cert_path, fs::Permissions::from_mode(0o644));

        let cfg = render_haproxy_config(mode, listen_addr, backends);
        let cfg_path = temp_dir.join("haproxy.cfg");
        fs::write(&cfg_path, &cfg).map_err(|e| format!("write haproxy.cfg: {e}"))?;
        let _ = fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o644));

        let mount = format!("{}:/usr/local/etc/haproxy:ro", temp_dir.display());
        let child = Command::new("docker")
            .args([
                "run",
                "--rm",
                "--name",
                &container_name,
                "--network",
                "host",
                "-v",
                &mount,
                HAPROXY_IMAGE,
                "haproxy",
                "-f",
                "/usr/local/etc/haproxy/haproxy.cfg",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn docker haproxy: {e}"))?;

        let mut inst = Self {
            listen_addr,
            container_name,
            temp_dir,
            child: Some(child),
        };

        // Wait until HAProxy binds and accepts loopback connections (max 5s).
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(ref mut ch) = inst.child
                && let Ok(Some(status)) = ch.try_wait()
            {
                let mut err_msg = String::new();
                if let Some(mut se) = ch.stderr.take() {
                    let _ = io::Read::read_to_string(&mut se, &mut err_msg);
                }
                return Err(format!(
                    "haproxy exited prematurely ({status}): {}",
                    err_msg.trim()
                ));
            }
            if TcpStream::connect_timeout(&listen_addr, Duration::from_millis(50)).is_ok() {
                // Brief settle so HAProxy finishes accept setup cleanly.
                thread::sleep(Duration::from_millis(30));
                return Ok(inst);
            }
            thread::sleep(Duration::from_millis(25));
        }

        Err(format!(
            "timed out waiting for haproxy container {} on {listen_addr}",
            inst.container_name
        ))
    }

    pub fn addr(&self) -> SocketAddr {
        self.listen_addr
    }
}

impl Drop for HaproxyInstance {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.container_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(mut ch) = self.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

fn pick_ephemeral_loopback_addr() -> io::Result<SocketAddr> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    let addr = l.local_addr()?;
    drop(l);
    Ok(addr)
}

fn render_haproxy_config(
    mode: HaproxyMode,
    listen_addr: SocketAddr,
    backends: &[SocketAddr],
) -> String {
    let mut out = String::new();
    match mode {
        HaproxyMode::TcpSniPassthrough => {
            let _ = writeln!(
                out,
                "global\n  nbthread 1\n  maxconn 16384\n\
                 defaults\n  mode tcp\n  timeout connect 5s\n  timeout client 60s\n  timeout server 60s\n\
                 frontend ft_sni\n  bind {listen_addr}\n  tcp-request inspect-delay 5s\n  \
                 tcp-request content accept if {{ req_ssl_hello_type 1 }}\n  \
                 use_backend bk_sni if {{ req.ssl_sni -i {BENCH_SNI_HOST} }}\n  \
                 default_backend bk_sni\n\
                 backend bk_sni\n  mode tcp\n  balance leastconn"
            );
            for (i, addr) in backends.iter().enumerate() {
                let _ = writeln!(out, "  server r{i} {addr} send-proxy-v2");
            }
        }
        HaproxyMode::L7TlsH2 => {
            let _ = writeln!(
                out,
                "global\n  nbthread 1\n  maxconn 16384\n  \
                 ssl-default-bind-options ssl-min-ver TLSv1.3 no-tls-tickets\n\
                 defaults\n  mode http\n  timeout connect 5s\n  timeout client 60s\n  timeout server 60s\n  timeout http-keep-alive 60s\n\
                 frontend ft_h2\n  bind {listen_addr} ssl crt /usr/local/etc/haproxy/cert.pem alpn h2,http/1.1\n  \
                 option forwardfor\n  \
                 http-request set-header Forwarded \"for=%[src]\"\n  \
                 default_backend bk_h2\n\
                 backend bk_h2\n  mode http\n  balance leastconn\n  http-reuse always"
            );
            for (i, addr) in backends.iter().enumerate() {
                let _ = writeln!(out, "  server r{i} {addr} proto h2 maxconn 256");
            }
        }
    }
    out
}
