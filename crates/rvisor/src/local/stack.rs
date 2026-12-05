use std::fs;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::hex_encode;

use crate::sim::{SimConfig, SimServer};

use super::config::{EffectiveBackend, LocalMode, LocalUpOptions, MAX_LOCAL_WORKERS, WorkerKind};
use super::fixtures::{
    LocalGuest, LocalShellGuest, VividWorkerWiring, client_api_url, client_rpc_url,
    create_api_key_file_if_missing, find_fixtures_dir, find_ubuntu_tarball, resolve_vivid_wiring,
    seed_fixture_blobs, seed_ubuntu_shell_blob, write_ephemeral_key_file,
};
use super::health::{
    client_addr_for_bind, find_binary, find_workspace_root, wait_for_addr_or_stdout,
    wait_for_enroll_listen, wait_for_health, wait_for_rpc_listen, wait_for_unix_socket,
    write_file_atomic,
};
use super::process::{
    ChildGuard, DataUnixBridge, DockerCidGuard, PidFileGuard, TempDirGuard, UnixSocketPathGuard,
    build_macos_docker_spec, check_log_dir, format_pid_file_lines, install_termination_flag,
    write_env_file,
};
use super::spawn::{
    LocalEdge, WorkerBins, WorkerDataSocket, WorkerPagerSockets, add_worker_edge,
    build_api_command, build_data_relay_command, build_pager_command, build_scheduler_command,
    build_worker_command, check_edge_capability, start_data_service, start_edge,
    try_start_data_service,
};

pub struct LocalStack {
    pub(super) edge: Option<LocalEdge>,
    api_addr: SocketAddr,
    pub(super) api_url: String,
    internal_api_addr: Option<SocketAddr>,
    pub(super) internal_api_url: Option<String>,
    rpc_addr: Option<SocketAddr>,
    pub(super) rpc_url: Option<String>,
    enroll_addr: Option<SocketAddr>,
    data_addr: Option<SocketAddr>,
    pub(super) data_url: Option<String>,
    data_socket: Option<PathBuf>,
    pub(super) data_worker_socket: Option<PathBuf>,
    pub(super) pager_socket: Option<PathBuf>,
    pub(super) guest: Option<LocalGuest>,
    pub(super) shell_guest: Option<LocalShellGuest>,
    pub(super) vivid: Option<VividWorkerWiring>,
    pub(super) api_key_file: Option<PathBuf>,
    /// The API's URL when it serves beyond loopback without a key.
    exposed_without_auth: Option<String>,
    backend: EffectiveBackend,
    strict_g1: bool,
    state_dir: PathBuf,
    // Drop order is declaration order: stop worker/pager/data-relay/edge/api/scheduler/data
    // children before closing the data Unix socket bridge / unlinking sockets and removing
    // temp dirs.
    pub(super) children: Vec<ChildGuard>,
    _pid_file_guard: Option<PidFileGuard>,
    _data_bridge: Option<DataUnixBridge>,
    _data_worker_socket_guard: Option<UnixSocketPathGuard>,
    _pager_socket_guard: Option<UnixSocketPathGuard>,
    _pager_admin_socket_guard: Option<UnixSocketPathGuard>,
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
                    let internal_api_url =
                        real_parts.internal_api_addr.map(|a| format!("http://{a}"));
                    Self {
                        edge: real_parts.edge,
                        api_addr: real_parts.api_addr,
                        api_url: format!("http://{}", real_parts.api_addr),
                        internal_api_addr: real_parts.internal_api_addr,
                        internal_api_url,
                        rpc_addr: real_parts.rpc_addr,
                        rpc_url,
                        enroll_addr: real_parts.enroll_addr,
                        data_addr: real_parts.data_addr,
                        data_url,
                        data_socket: real_parts.data_socket,
                        data_worker_socket: real_parts.data_worker_socket,
                        pager_socket: real_parts.pager_socket,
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
                        _pager_socket_guard: real_parts.pager_socket_guard,
                        _pager_admin_socket_guard: real_parts.pager_admin_socket_guard,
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
                    "RVISOR_SPEC_DIGEST={}\nRVISOR_IMAGE_ID={}\n",
                    hex_encode(&guest.spec_digest),
                    hex_encode(&guest.image_id)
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

        // Reverse child order so drop terminates workers -> pager / data-relay -> edge -> api ->
        // scheduler -> data cleanly.
        stack.children.reverse();
        Ok(stack)
    }

    pub fn api_addr(&self) -> SocketAddr {
        self.api_addr
    }

    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    pub fn internal_api_addr(&self) -> Option<SocketAddr> {
        self.internal_api_addr
    }

    pub fn internal_api_url(&self) -> Option<&str> {
        self.internal_api_url.as_deref()
    }

    /// `rvrp://` endpoint of `rvisor-infra-api --rpc-listen` (real direct mode only).
    pub fn rpc_url(&self) -> Option<&str> {
        self.rpc_url.as_deref()
    }

    pub fn enroll_addr(&self) -> Option<SocketAddr> {
        self.enroll_addr
    }

    /// Worker enrollment HTTP endpoint of `rvisor-infra-api --enroll-listen` (real direct mode).
    pub fn enroll_url(&self) -> Option<String> {
        self.enroll_addr.map(|a| format!("http://{a}"))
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

    /// Host Unix domain socket served by `rvisor-worker --personality pager` (`--pager`) and
    /// passed to real `rvisor-worker` processes via `--pager-socket`.
    pub fn pager_socket(&self) -> Option<&Path> {
        self.pager_socket.as_deref()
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
        if let Some(enroll_url) = self.enroll_url() {
            eprintln!("[rvisor local] worker enrollment endpoint at {enroll_url}");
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
        if let Some(ref pager_socket) = self.pager_socket {
            eprintln!(
                "[rvisor local] pager daemon socket at {}",
                pager_socket.display()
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
        if let Some(ref internal_url) = self.internal_api_url {
            lines.push_str(&format!("RVISOR_INTERNAL_URL={internal_url}\n"));
        }
        if let Some(ref rpc_url) = self.rpc_url {
            lines.push_str(&format!("RVISOR_RPC_URL={rpc_url}\n"));
        }
        if let Some(enroll_url) = self.enroll_url() {
            lines.push_str(&format!("RVISOR_ENROLL_URL={enroll_url}\n"));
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
        if let Some(ref pager_socket) = self.pager_socket {
            lines.push_str(&format!("RVISOR_PAGER_SOCKET={}\n", pager_socket.display()));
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
        self._pager_socket_guard = None;
        self._pager_admin_socket_guard = None;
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
            api_url: api_url.clone(),
            internal_api_addr: Some(api_addr),
            internal_api_url: Some(api_url),
            rpc_addr: None,
            rpc_url: None,
            enroll_addr: None,
            data_addr: None,
            data_url: None,
            data_socket: None,
            data_worker_socket: None,
            pager_socket: None,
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
            _pager_socket_guard: None,
            _pager_admin_socket_guard: None,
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
        let internal_api_url = parts.internal_api_addr.map(|a| format!("http://{a}"));
        Ok(Self {
            edge: parts.edge,
            api_addr: parts.api_addr,
            api_url: format!("http://{}", parts.api_addr),
            internal_api_addr: parts.internal_api_addr,
            internal_api_url,
            rpc_addr: parts.rpc_addr,
            rpc_url,
            enroll_addr: parts.enroll_addr,
            data_addr: parts.data_addr,
            data_url,
            data_socket: parts.data_socket,
            data_worker_socket: parts.data_worker_socket,
            pager_socket: parts.pager_socket,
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
            _pager_socket_guard: parts.pager_socket_guard,
            _pager_admin_socket_guard: parts.pager_admin_socket_guard,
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

pub(super) struct RealParts {
    pub(super) edge: Option<LocalEdge>,
    pub(super) api_addr: SocketAddr,
    pub(super) internal_api_addr: Option<SocketAddr>,
    pub(super) rpc_addr: Option<SocketAddr>,
    pub(super) enroll_addr: Option<SocketAddr>,
    pub(super) data_addr: Option<SocketAddr>,
    pub(super) data_socket: Option<PathBuf>,
    pub(super) data_worker_socket: Option<PathBuf>,
    pub(super) pager_socket: Option<PathBuf>,
    pub(super) data_bridge: Option<DataUnixBridge>,
    pub(super) data_worker_socket_guard: Option<UnixSocketPathGuard>,
    pub(super) pager_socket_guard: Option<UnixSocketPathGuard>,
    pub(super) pager_admin_socket_guard: Option<UnixSocketPathGuard>,
    pub(super) backend: EffectiveBackend,
    pub(super) children: Vec<ChildGuard>,
    pub(super) docker_cid: Option<DockerCidGuard>,
    pub(super) guest: Option<LocalGuest>,
    pub(super) shell_guest: Option<LocalShellGuest>,
    pub(super) vivid: Option<VividWorkerWiring>,
}

pub(super) fn start_real_components(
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
            if !opts.pager {
                spec.args.push("--no-pager".to_owned());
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
            None,
            &mut children,
            opts.startup_timeout,
            opts.api_key.as_deref(),
            shutdown,
            0,
        )?;
        return Ok(RealParts {
            edge: None,
            api_addr: spec.api_addr,
            internal_api_addr: None,
            rpc_addr: None,
            enroll_addr: None,
            data_addr: None,
            data_socket: None,
            data_worker_socket: None,
            pager_socket: None,
            data_bridge: None,
            data_worker_socket_guard: None,
            pager_socket_guard: None,
            pager_admin_socket_guard: None,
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
        && opts.pager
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
            None,
            &mut children,
            opts.startup_timeout,
            opts.api_key.as_deref(),
            shutdown,
            0,
        )?;
        return Ok(RealParts {
            edge: None,
            api_addr,
            internal_api_addr: None,
            rpc_addr: None,
            enroll_addr: None,
            data_addr: None,
            data_socket: None,
            data_worker_socket: None,
            pager_socket: None,
            data_bridge: None,
            data_worker_socket_guard: None,
            pager_socket_guard: None,
            pager_admin_socket_guard: None,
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

    let (peer_key_file, secrets_seal_key_file) = if matches!(worker_bins, WorkerBins::Warden { .. })
    {
        let peer_path = state_dir.join("peer.key");
        write_ephemeral_key_file(&peer_path)?;
        let seal_path = state_dir.join("secrets-seal.key");
        write_ephemeral_key_file(&seal_path)?;
        (Some(peer_path), Some(seal_path))
    } else {
        (None, None)
    };

    let sched_addr_file = state_dir.join("sched.addr");
    let api_addr_file = state_dir.join("api.addr");
    let api_internal_addr_file = state_dir.join("api-internal.addr");
    let api_enroll_addr_file = state_dir.join("api-enroll.addr");
    for path in [
        &sched_addr_file,
        &api_addr_file,
        &api_internal_addr_file,
        &api_enroll_addr_file,
    ] {
        if let Err(e) = fs::remove_file(path)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(format!("failed to remove stale `{}`: {e}", path.display()));
        }
    }

    // Start `rvisor-infra-data` FIRST so both `rvisor-infra-scheduler` (live billing) and
    // `rvisor-infra-api` (durable ControlStore / function pools) can wire `--data-addr`, and so
    // reverse-order shutdown tears down workers -> pager / data-relay -> edge -> api -> scheduler
    // -> data cleanly.
    let mut children = Vec::with_capacity(6 + opts.workers);
    let require_data = opts.data_relay && matches!(worker_bins, WorkerBins::Warden { .. });
    let mut data_addr = None;
    if let Some((addr, data_child)) = start_data_service(opts, state_dir, shutdown, require_data)? {
        data_addr = Some(addr);
        children.push(data_child);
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
        data_addr,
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
    children.push(sched_child);

    let api_blob_dir =
        matches!(worker_bins, WorkerBins::Warden { .. }).then_some(blob_dir.as_path());
    let mut api_cmd = build_api_command(
        &api_bin,
        sched_addr,
        &api_state,
        &api_addr_file,
        &api_internal_addr_file,
        Some(&api_enroll_addr_file),
        data_addr,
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
    let bound_internal_addr = wait_for_addr_or_stdout(
        &api_internal_addr_file,
        &mut api_child,
        "rvisor-infra-api",
        opts.startup_timeout,
        shutdown,
    )?;
    let internal_api_addr = client_addr_for_bind(bound_internal_addr);
    let rpc_addr = wait_for_rpc_listen(&mut api_child, opts.startup_timeout, shutdown)?
        .map(client_addr_for_bind);
    let enroll_addr = wait_for_enroll_listen(
        &api_enroll_addr_file,
        &mut api_child,
        opts.startup_timeout,
        shutdown,
    )?
    .map(client_addr_for_bind);
    children.push(api_child);

    let edge = if let Some(secrets) = &edge_secrets {
        let (edge, child) = start_edge(
            opts,
            state_dir,
            internal_api_addr,
            sched_addr.port(),
            secrets.path(),
            shutdown,
        )?;
        children.push(child);
        Some(edge)
    } else {
        None
    };

    // Wire in-sandbox `/run/rvisor/data` for `--worker real` using either:
    // - `--data-relay`: `rvisor-worker --personality data` relay (`--data-worker-socket`), or
    // - default: in-process Unix->TCP `DataUnixBridge` (`--data-socket`).
    let mut data_socket = None;
    let mut data_worker_socket = None;
    let mut data_bridge = None;
    let mut data_worker_socket_guard = None;
    if let Some(addr) = data_addr
        && let WorkerBins::Warden { worker_bin, .. } = &worker_bins
    {
        if opts.data_relay {
            let guard =
                UnixSocketPathGuard::allocate(state_dir, "data-worker.sock", "rv-dw", "dw.sock")?;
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

    // Start local `rvisor-worker --personality pager` before spawning real workers so each worker
    // receives `--pager-socket` and `--pager-admin-socket`.
    let mut pager_socket = None;
    let mut pager_admin_socket = None;
    let mut pager_socket_guard = None;
    let mut pager_admin_socket_guard = None;
    if opts.pager
        && let WorkerBins::Warden { worker_bin, .. } = &worker_bins
    {
        let pager_cache_dir = state_dir.join("pager-cache");
        fs::create_dir_all(&pager_cache_dir)
            .map_err(|e| format!("failed to create `{}`: {e}", pager_cache_dir.display()))?;
        let sock_guard = UnixSocketPathGuard::allocate(state_dir, "pager.sock", "rv-pg", "p.sock")?;
        let admin_guard =
            UnixSocketPathGuard::allocate(state_dir, "pager-admin.sock", "rv-pa", "pa.sock")?;
        for sock in [sock_guard.path(), admin_guard.path()] {
            if let Err(e) = fs::remove_file(sock)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(format!(
                    "failed to remove stale pager socket `{}`: {e}",
                    sock.display()
                ));
            }
        }
        let mut pager_cmd = build_pager_command(
            worker_bin,
            &pager_cache_dir,
            &blob_dir,
            sock_guard.path(),
            admin_guard.path(),
        );
        let mut pager_child = ChildGuard::spawn(
            &mut pager_cmd,
            "rvisor-worker-pager",
            opts.log_dir.as_deref(),
        )?;
        wait_for_unix_socket(
            sock_guard.path(),
            &mut pager_child,
            "rvisor-worker-pager",
            opts.startup_timeout,
            shutdown,
        )?;
        children.push(pager_child);
        pager_socket = Some(sock_guard.path().to_path_buf());
        pager_admin_socket = Some(admin_guard.path().to_path_buf());
        pager_socket_guard = Some(sock_guard);
        pager_admin_socket_guard = Some(admin_guard);
    }

    let worker_data_socket = if let Some(ref sock) = data_worker_socket {
        Some(WorkerDataSocket::Relay(sock.as_path()))
    } else {
        data_socket.as_deref().map(WorkerDataSocket::Direct)
    };
    let worker_pager_sockets = match (pager_socket.as_deref(), pager_admin_socket.as_deref()) {
        (Some(socket), Some(admin_socket)) => Some(WorkerPagerSockets {
            socket,
            admin_socket,
        }),
        _ => None,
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
                    secrets_seal_key_file.as_deref(),
                    worker_pager_sockets,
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
        Some(internal_api_addr),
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
        internal_api_addr: Some(internal_api_addr),
        rpc_addr,
        enroll_addr,
        data_addr,
        data_socket,
        data_worker_socket,
        pager_socket,
        data_bridge,
        data_worker_socket_guard,
        pager_socket_guard,
        pager_admin_socket_guard,
        backend: EffectiveBackend::RealDirect,
        children,
        docker_cid: None,
        guest,
        shell_guest,
        vivid,
    })
}
