use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::json::JsonValue;

use super::config::{DEV_DOCKER_IMAGE, WorkerKind};
use super::health::write_file_atomic;
use super::stack::LocalStack;

pub struct TempDirGuard {
    pub(super) path: PathBuf,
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
    pub(super) finish_on_term: bool,
    pub(super) label: String,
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

    pub(super) fn spawn_with_logs(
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
    pub(super) fn running_null_worker(&mut self) -> Option<&Child> {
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

pub(super) fn check_log_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create log directory `{}`: {e}", dir.display()))?;
    let probe = dir.join(format!(".probe.{}", std::process::id()));
    fs::File::create(&probe)
        .map_err(|e| format!("log directory `{}` is not writable: {e}", dir.display()))?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

pub(super) fn open_child_logs(dir: &Path, label: &str) -> Result<(fs::File, fs::File), String> {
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

pub(super) const DRAIN_CHUNK_BYTES: usize = 64 * 1024;
pub(super) const TAIL_MAX_BYTES: usize = 32 * 1024;
pub(super) const TAIL_KEEP_BYTES: usize = 16 * 1024;

pub(super) fn drain_pipe<R: Read>(pipe: R, sink: Arc<Mutex<String>>, mut log: Option<fs::File>) {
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
pub(super) struct DockerCidGuard {
    pub(super) cid_file: PathBuf,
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

pub(super) struct PidFileGuard(pub(super) PathBuf);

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

pub(super) fn pick_ephemeral_port() -> Result<u16, String> {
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

pub fn format_env_file(stack: &LocalStack, api_key: Option<&str>) -> String {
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

pub(super) fn write_env_file(
    path: &Path,
    stack: &LocalStack,
    api_key: Option<&str>,
) -> Result<(), String> {
    write_file_atomic(path, &format_env_file(stack, api_key))
}

/// Safe upper bound for `sockaddr_un.sun_path` across macOS (104) and Linux (108).
pub(super) const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

/// RAII guard for a Unix socket path (and any fallback short temporary directory).
/// Unlinks the socket file on drop so killed child processes never leave stale sockets behind.
pub(super) struct UnixSocketPathGuard {
    pub(super) path: PathBuf,
    _owned_dir: Option<TempDirGuard>,
}

impl UnixSocketPathGuard {
    pub(super) fn allocate(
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

    pub(super) fn path(&self) -> &Path {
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
pub(super) type BridgePeer = (
    Arc<std::os::unix::net::UnixStream>,
    Arc<std::net::TcpStream>,
);

#[cfg(unix)]
pub(super) type ActiveBridgePeers = Mutex<std::collections::HashMap<u64, BridgePeer>>;

#[cfg(unix)]
pub(super) struct DataUnixBridge {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    active_peers: Arc<ActiveBridgePeers>,
    accept_thread: Option<thread::JoinHandle<()>>,
    _owned_sock_dir: Option<TempDirGuard>,
}

#[cfg(unix)]
impl DataUnixBridge {
    pub(super) fn start(state_dir: &Path, upstream_addr: SocketAddr) -> Result<Self, String> {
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

    pub(super) fn socket_path(&self) -> &Path {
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
pub(super) struct DataUnixBridge;

#[cfg(not(unix))]
impl DataUnixBridge {
    fn start(_state_dir: &Path, _upstream_addr: SocketAddr) -> Result<Self, String> {
        Err("Unix domain sockets are unsupported on this platform".to_owned())
    }

    fn socket_path(&self) -> &Path {
        Path::new("")
    }
}
