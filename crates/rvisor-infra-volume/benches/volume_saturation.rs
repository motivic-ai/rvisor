#![forbid(unsafe_code)]

//! Multi-peer saturation benchmark for `rvisor-infra-volume` + `SharedVolumeMount`.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-volume --bench volume_saturation
//! cargo bench -p rvisor-infra-volume --bench volume_saturation -- --quick
//! ```

#[path = "volume_saturation/control.rs"]
mod control;
#[path = "volume_saturation/core.rs"]
mod core;

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_infra_volume::{ROOT_INODE, VolumeClient, VolumeConfig, VolumeRequest, VolumeResponse};
use rvisor_protocol::{JobId, PlacementEpoch};

use crate::control::{
    ACCEPT_PEER_TIMEOUT, CtrlMessage, PeerAssignment, PeerOutcome, PeerRole, accept_with_timeout,
    measure_clock_offset, recv_ctrl, run_peer_connect, run_peer_listen, send_ctrl,
};
use crate::core::{
    BlobKind, ClockOffsetSample, ExpectedWriterState, ObserverReport, ScenarioKind, TtoSummary,
    WriterReport, clock_ticks_per_sec, delete_s3_run_keys, detect_storage_label,
    format_host_counts, host_label, median_f64, min_max_f64, now_unix_ns, open_s3_store_from_env,
    plan_host_placement, s3_env_configured, sample_proc_cpu_ticks, sample_proc_write_bytes,
    sleep_until_unix_ns, split_tto_samples_by_host, summarize_tto_i64,
};

const CTRL_IO_TIMEOUT: Duration = Duration::from_secs(600);
const FULL_WRITER_SWEEP: [u32; 7] = [1, 2, 4, 8, 16, 32, 64];
const FULL_READER_SWEEP: [u32; 3] = [1, 4, 16];

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            env::temp_dir().join(format!("rvisor-volsat-{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&path)
            .map_err(|e| format!("create temp dir {}: {e}", path.display()))?;
        Ok(Self(path))
    }

    fn new_in(parent: &Path, label: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("rvisor-volsat-{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| format!("create state subdir: {e}"))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl ChildGuard {
    fn id(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Debug)]
struct DriverConfig {
    seconds: f64,
    warmup_secs: f64,
    reps: usize,
    max_writers: u32,
    quick: bool,
    sweep_all: bool,
    scenario_filter: Option<ScenarioKind>,
    state_dir: Option<PathBuf>,
    remote_peers: Option<Vec<String>>,
    remote_blob_dir: Option<PathBuf>,
    blob_kind: BlobKind,
    run_id: String,
    service_listen: String,
    service_advertise: Option<String>,
}

enum CliMode {
    Driver(DriverConfig),
    PeerConnect(String),
    PeerListen(String),
}

fn parse_cli() -> Result<CliMode, String> {
    let raw: Vec<String> = env::args().skip(1).collect();
    let args: &[String] = match raw.first().map(String::as_str) {
        Some("--") => &raw[1..],
        _ => &raw[..],
    };

    if args.first().map(String::as_str) == Some("peer") {
        let mut connect: Option<String> = None;
        let mut listen: Option<String> = None;
        let mut i = 1usize;
        while i < args.len() {
            match args[i].as_str() {
                "--connect" => {
                    i += 1;
                    connect = Some(args.get(i).ok_or("--connect requires an address")?.clone());
                }
                "--listen" => {
                    i += 1;
                    listen = Some(args.get(i).ok_or("--listen requires an address")?.clone());
                }
                other => return Err(format!("unknown peer argument: {other}")),
            }
            i += 1;
        }
        return match (connect, listen) {
            (Some(addr), None) => Ok(CliMode::PeerConnect(addr)),
            (None, Some(addr)) => Ok(CliMode::PeerListen(addr)),
            _ => {
                Err("peer mode requires exactly one of --connect <addr> or --listen <addr>".into())
            }
        };
    }

    let mut seconds = 5.0f64;
    let mut seconds_set = false;
    let mut reps = 3usize;
    let mut reps_set = false;
    let mut max_writers = 64u32;
    let mut max_writers_set = false;
    let mut quick = false;
    let mut sweep_all = false;
    let mut scenario_filter: Option<ScenarioKind> = None;
    let mut state_dir: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--bench" => {}
            "--quick" => quick = true,
            "--sweep-all" => sweep_all = true,
            "--seconds" => {
                i += 1;
                let v = args.get(i).ok_or("--seconds requires a value")?;
                seconds = v
                    .parse::<f64>()
                    .map_err(|_| format!("invalid --seconds `{v}`"))?;
                if seconds <= 0.0 {
                    return Err("--seconds must be > 0".into());
                }
                seconds_set = true;
            }
            "--reps" => {
                i += 1;
                let v = args.get(i).ok_or("--reps requires a value")?;
                reps = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --reps `{v}`"))?;
                if reps == 0 {
                    return Err("--reps must be >= 1".into());
                }
                reps_set = true;
            }
            "--max-writers" => {
                i += 1;
                let v = args.get(i).ok_or("--max-writers requires a value")?;
                max_writers = v
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --max-writers `{v}`"))?;
                if max_writers == 0 {
                    return Err("--max-writers must be >= 1".into());
                }
                max_writers_set = true;
            }
            "--scenario" => {
                i += 1;
                let v = args.get(i).ok_or("--scenario requires a name")?;
                scenario_filter = Some(
                    ScenarioKind::from_name(v)
                        .ok_or_else(|| format!("unknown --scenario `{v}`"))?,
                );
            }
            "--state-dir" => {
                i += 1;
                let v = args.get(i).ok_or("--state-dir requires a directory")?;
                if v.trim().is_empty() {
                    return Err("--state-dir must be non-empty".into());
                }
                state_dir = Some(PathBuf::from(v));
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    let warmup_secs = if quick {
        if !seconds_set {
            seconds = 0.3;
        }
        if !reps_set {
            reps = 1;
        }
        if !max_writers_set {
            max_writers = 2;
        }
        0.1f64.min(seconds * 0.5)
    } else {
        1.0f64.min(seconds * 0.5)
    };

    if state_dir.is_none() {
        state_dir = env::var_os("RVISOR_VOLSAT_STATE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
    }

    let remote_peers = env::var("RVISOR_VOLSAT_PEERS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
    let blob_kind = if s3_env_configured() {
        BlobKind::S3
    } else {
        BlobKind::LocalDir
    };
    let remote_blob_dir = env::var_os("RVISOR_VOLSAT_BLOB_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if remote_peers.is_some() && blob_kind == BlobKind::LocalDir && remote_blob_dir.is_none() {
        return Err(
            "RVISOR_VOLSAT_BLOB_DIR or RVISOR_VOLUME_S3_ENDPOINT must be set when RVISOR_VOLSAT_PEERS is set"
                .into(),
        );
    }
    let service_listen = env::var("RVISOR_VOLSAT_SERVICE_LISTEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if remote_peers.is_some() {
                "0.0.0.0:0".into()
            } else {
                "127.0.0.1:0".into()
            }
        });
    let service_advertise = env::var("RVISOR_VOLSAT_SERVICE_ADVERTISE")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let run_id = format!("volsat-{:016x}-{}", now_unix_ns(), std::process::id());

    Ok(CliMode::Driver(DriverConfig {
        seconds,
        warmup_secs,
        reps,
        max_writers,
        quick,
        sweep_all,
        scenario_filter,
        state_dir,
        remote_peers,
        remote_blob_dir,
        blob_kind,
        run_id,
        service_listen,
        service_advertise,
    }))
}

fn discover_volume_binary() -> Result<(PathBuf, &'static str), String> {
    if let Some(p) = option_env!("CARGO_BIN_EXE_rvisor-infra-volume") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Ok((pb, "compile-time CARGO_BIN_EXE_rvisor-infra-volume"));
        }
    }
    if let Some(p) = env::var_os("CARGO_BIN_EXE_rvisor-infra-volume") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Ok((pb, "runtime CARGO_BIN_EXE_rvisor-infra-volume"));
        }
    }

    let exe = env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let exe_dir = exe.parent().ok_or("current_exe has no parent directory")?;
    let profile_dir = if exe_dir.file_name().and_then(|s| s.to_str()) == Some("deps") {
        exe_dir.parent().unwrap_or(exe_dir)
    } else {
        exe_dir
    };
    let candidate = profile_dir.join("rvisor-infra-volume");
    if candidate.is_file() {
        return Ok((candidate, "build-relative discovery"));
    }

    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args([
        "build",
        "-p",
        "rvisor-infra-volume",
        "--bin",
        "rvisor-infra-volume",
    ]);
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }
    if let Some(target_dir) = profile_dir.parent() {
        cmd.env("CARGO_TARGET_DIR", target_dir);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed invoking cargo to build rvisor-infra-volume: {e}"))?;
    if !status.success() {
        return Err(format!(
            "cargo build rvisor-infra-volume exited with {status}"
        ));
    }
    if candidate.is_file() {
        return Ok((candidate, "build-relative discovery (built on demand)"));
    }
    Err(format!(
        "rvisor-infra-volume binary not found at {}",
        candidate.display()
    ))
}

struct RunningService {
    _guard: ChildGuard,
    pid: u32,
    bound_addr: SocketAddr,
}

fn spawn_volume_service(
    bin: &Path,
    blob_dir: &Path,
    state_dir: &Path,
    addr_file: &Path,
    listen: &str,
) -> Result<RunningService, String> {
    let mut child = Command::new(bin)
        .args([
            "--blob-dir",
            blob_dir.to_str().ok_or("non-utf8 blob_dir")?,
            "--state-dir",
            state_dir.to_str().ok_or("non-utf8 state_dir")?,
            "--listen",
            listen,
            "--addr-file",
            addr_file.to_str().ok_or("non-utf8 addr_file")?,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", bin.display()))?;

    let stdout = child.stdout.take().ok_or("missing piped stdout")?;
    let guard = ChildGuard(child);
    let pid = guard.id();

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("read rvisor-infra-volume stdout: {e}"))?;
        if n == 0 {
            return Err("rvisor-infra-volume exited before printing listening=".into());
        }
        if let Some(rest) = line.trim().strip_prefix("listening=") {
            let bound_addr: SocketAddr = rest
                .parse()
                .map_err(|e| format!("invalid listening address `{rest}`: {e}"))?;
            return Ok(RunningService {
                _guard: guard,
                pid,
                bound_addr,
            });
        }
    }
}

fn query_log_index(client: &mut VolumeClient, volume_id: u64) -> Result<u64, String> {
    match client
        .call(0, 0, VolumeRequest::GetVolumeInfo { volume_id })
        .map_err(|e| format!("GetVolumeInfo: {e}"))?
    {
        VolumeResponse::VolumeInfo { log_index, .. } => Ok(log_index),
        other => Err(format!("unexpected GetVolumeInfo response: {other:?}")),
    }
}

fn setup_volume_and_shared_file(
    client: &mut VolumeClient,
    volume_id: u64,
    scenario: ScenarioKind,
) -> Result<u64, String> {
    match client
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id,
                config: VolumeConfig::default(),
            },
        )
        .map_err(|e| format!("CreateVolume: {e}"))?
    {
        VolumeResponse::VolumeCreated { .. } => {}
        other => return Err(format!("unexpected CreateVolume response: {other:?}")),
    }

    if !scenario.uses_shared_file() {
        return Ok(0);
    }

    let session_id = match client
        .call(
            0,
            2,
            VolumeRequest::OpenSession {
                volume_id,
                tenant_id: 0,
                job_id: JobId::new(1, 1),
                placement_epoch: PlacementEpoch(1),
                client_instance: 0,
                held_leases: Vec::new(),
            },
        )
        .map_err(|e| format!("admin OpenSession: {e}"))?
    {
        VolumeResponse::SessionOpened { session_id, .. } => session_id,
        other => return Err(format!("unexpected OpenSession response: {other:?}")),
    };

    match client
        .call(
            session_id,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: scenario.shared_file_name().to_owned(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .map_err(|e| format!("admin Create shared file: {e}"))?
    {
        VolumeResponse::Attr { attr } => Ok(attr.inode),
        other => Err(format!("unexpected Create response: {other:?}")),
    }
}

#[derive(Clone, Debug)]
struct RepMetrics {
    ops_per_sec: f64,
    mib_per_sec: f64,
    tto: TtoSummary,
    same_tto: TtoSummary,
    skipped_records: u64,
    min_writer_ops: u64,
    max_writer_ops: u64,
    fairness_ratio: f64,
    starvation_max_wait_ms: f64,
    svc_cpu_per_s: f64,
    writer_cpu_sum_per_s: f64,
    writer_cpu_max_per_s: f64,
    reader_cpu_sum_per_s: f64,
    reader_cpu_max_per_s: f64,
    svc_write_mib_per_s: f64,
    wal_commits_per_s: f64,
    errors: BTreeMap<String, u64>,
    lost_count: u64,
    loss_details: Vec<String>,
}

fn connect_remote_peer_stream(addr: &str, host_name: &str) -> Result<TcpStream, String> {
    let sa = addr
        .to_socket_addrs()
        .map_err(|e| format!("resolve remote peer {host_name}: {e}"))?
        .next()
        .ok_or_else(|| format!("remote peer {host_name} resolved to nothing"))?;
    let stream = TcpStream::connect_timeout(&sa, Duration::from_secs(30))
        .map_err(|e| format!("connect remote peer {host_name}: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(CTRL_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CTRL_IO_TIMEOUT));
    Ok(stream)
}

fn spawn_local_peer(
    self_exe: &Path,
    driver_addr: SocketAddr,
    listener: &TcpListener,
) -> Result<(ChildGuard, TcpStream), String> {
    let child = Command::new(self_exe)
        .args(["peer", "--connect", &driver_addr.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("spawn local peer: {e}"))?;
    let mut guard = ChildGuard(child);
    let stream = accept_with_timeout(listener, &mut guard.0, ACCEPT_PEER_TIMEOUT)?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(CTRL_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CTRL_IO_TIMEOUT));
    Ok((guard, stream))
}

#[derive(Copy, Clone, Debug)]
struct PointSpec {
    scenario: ScenarioKind,
    writers: u32,
    readers: u32,
    op_bytes: u64,
}

fn run_one_rep(
    cfg: &DriverConfig,
    vol_bin: &Path,
    self_exe: &Path,
    spec: PointSpec,
    rep_idx: usize,
) -> Result<RepMetrics, String> {
    let PointSpec {
        scenario,
        writers,
        readers,
        op_bytes,
    } = spec;
    let rep_tag = format!("sc{}-w{writers}-r{readers}-t{rep_idx}", scenario as u8);
    let tmp = TempDirGuard::new(&rep_tag)?;
    let (svc_blob_dir, peer_blob_dir, cleanup_remote_blob_dir) = match cfg.blob_kind {
        BlobKind::S3 => {
            // The volume service never reads extent data blobs in these scenarios (it only
            // writes CoW tree index blobs), so give it an empty local directory.
            let empty_svc = tmp.path().join("svc-blobs");
            fs::create_dir_all(&empty_svc)
                .map_err(|e| format!("create empty service blob dir: {e}"))?;
            (empty_svc, String::new(), None)
        }
        BlobKind::LocalDir => match &cfg.remote_blob_dir {
            Some(dir) => {
                let sub = dir.join(format!("volsat-{}-{rep_tag}", std::process::id()));
                fs::create_dir_all(&sub).map_err(|e| format!("create shared blob subdir: {e}"))?;
                let peer_str = sub.to_str().ok_or("non-utf8 blob_dir")?.to_owned();
                (sub.clone(), peer_str, Some(sub))
            }
            None => {
                let b = tmp.path().join("blobs");
                fs::create_dir_all(&b).map_err(|e| format!("create blob dir: {e}"))?;
                let peer_str = b.to_str().ok_or("non-utf8 blob_dir")?.to_owned();
                (b, peer_str, None)
            }
        },
    };
    let _state_guard = match &cfg.state_dir {
        Some(base) => Some(TempDirGuard::new_in(base, &format!("state-{rep_tag}"))?),
        None => None,
    };
    let state_dir = match &_state_guard {
        Some(g) => g.path().to_path_buf(),
        None => tmp.path().join("state"),
    };
    let addr_file = tmp.path().join("volume.addr");

    let service = spawn_volume_service(
        vol_bin,
        &svc_blob_dir,
        &state_dir,
        &addr_file,
        &cfg.service_listen,
    )?;
    let advertised_svc_addr = match &cfg.service_advertise {
        Some(adv) if adv.contains(':') => adv.clone(),
        Some(adv) => format!("{adv}:{}", service.bound_addr.port()),
        None => service.bound_addr.to_string(),
    };

    let volume_id = 1000u64 + (scenario as u64) * 100 + rep_idx as u64;
    let mut admin =
        VolumeClient::connect_tcp(service.bound_addr).map_err(|e| format!("admin connect: {e}"))?;
    admin
        .handshake()
        .map_err(|e| format!("admin handshake: {e}"))?;
    let shared_inode = setup_volume_and_shared_file(&mut admin, volume_id, scenario)?;

    let warmup_ms = (cfg.warmup_secs * 1000.0).round() as u64;
    let window_ms = (cfg.seconds * 1000.0).round() as u64;
    let total_peers = (writers + readers) as usize;
    let num_hosts = cfg.remote_peers.as_ref().map_or(1, Vec::len);
    let placement = plan_host_placement(num_hosts, writers, readers);
    if num_hosts >= 2 && readers >= 2 && !placement.all_writers_have_cross_host_observer() {
        return Err(format!(
            "placement invariant violated for hosts={num_hosts} W={writers} R={readers}"
        ));
    }

    let mut local_listener: Option<(TcpListener, SocketAddr)> = None;
    let mut peer_guards: Vec<ChildGuard> = Vec::new();
    let mut peer_streams: Vec<TcpStream> = Vec::with_capacity(total_peers);

    if let Some(ref remote_addrs) = cfg.remote_peers {
        for &host_idx in placement
            .writer_hosts
            .iter()
            .chain(placement.reader_hosts.iter())
        {
            let label = host_label(host_idx);
            let stream = connect_remote_peer_stream(&remote_addrs[host_idx], &label)?;
            peer_streams.push(stream);
        }
    } else {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind driver control: {e}"))?;
        let driver_addr = listener
            .local_addr()
            .map_err(|e| format!("driver local_addr: {e}"))?;
        for _ in 0..total_peers {
            let (guard, stream) = spawn_local_peer(self_exe, driver_addr, &listener)?;
            peer_guards.push(guard);
            peer_streams.push(stream);
        }
        local_listener = Some((listener, driver_addr));
    }

    for (idx, stream) in peer_streams.iter_mut().enumerate() {
        let role = if idx < writers as usize {
            PeerRole::Writer {
                writer_id: idx as u32,
            }
        } else {
            PeerRole::Observer {
                reader_id: (idx - writers as usize) as u32,
            }
        };
        let assign = PeerAssignment {
            service_addr: advertised_svc_addr.clone(),
            blob_dir: peer_blob_dir.clone(),
            run_id: cfg.run_id.clone(),
            volume_id,
            job_id: JobId::new(2, 100 + idx as u64),
            role,
            scenario,
            writer_count: writers,
            op_size_bytes: op_bytes,
            shared_inode,
            warmup_ms,
            window_ms,
        };
        send_ctrl(stream, &CtrlMessage::Assign(Box::new(assign)))?;
    }

    for stream in &mut peer_streams {
        match recv_ctrl(stream)? {
            CtrlMessage::Ready { blob_kind } => {
                if blob_kind != cfg.blob_kind {
                    return Err(format!(
                        "peer blob backend mismatch: driver expects {}, peer reported {}",
                        cfg.blob_kind.as_str(),
                        blob_kind.as_str()
                    ));
                }
            }
            CtrlMessage::Error(e) => return Err(format!("peer setup error: {e}")),
            other => return Err(format!("expected Ready from peer, got {other:?}")),
        }
    }

    let lead_ns = if cfg.remote_peers.is_some() {
        150_000_000
    } else {
        50_000_000
    };
    let start_unix_ns = now_unix_ns().saturating_add(lead_ns);
    for stream in &mut peer_streams {
        send_ctrl(stream, &CtrlMessage::Go { start_unix_ns })?;
    }

    let measure_start_ns = start_unix_ns.saturating_add(warmup_ms.saturating_mul(1_000_000));
    let measure_end_ns = measure_start_ns.saturating_add(window_ms.saturating_mul(1_000_000));

    sleep_until_unix_ns(measure_start_ns);
    let svc_cpu_start = sample_proc_cpu_ticks(service.pid);
    let svc_wr_start = sample_proc_write_bytes(service.pid);
    let wal_start = query_log_index(&mut admin, volume_id)?;
    let actual_start_ns = now_unix_ns();

    sleep_until_unix_ns(measure_end_ns);
    let svc_cpu_end = sample_proc_cpu_ticks(service.pid);
    let svc_wr_end = sample_proc_write_bytes(service.pid);
    let wal_end = query_log_index(&mut admin, volume_id)?;
    let actual_end_ns = now_unix_ns();

    // Receive all peer results concurrently so no peer blocks on a full TCP send buffer.
    let outcomes: Vec<Result<PeerOutcome, String>> = thread::scope(|s| {
        let handles: Vec<_> = peer_streams
            .into_iter()
            .map(|mut stream| {
                s.spawn(move || match recv_ctrl(&mut stream)? {
                    CtrlMessage::Result(out) => Ok(*out),
                    CtrlMessage::Error(e) => Err(format!("peer run error: {e}")),
                    other => Err(format!("expected Result from peer, got {other:?}")),
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("peer receiver thread panicked".into()))
            })
            .collect()
    });

    drop(peer_guards);

    let mut writer_reports: Vec<WriterReport> = Vec::with_capacity(writers as usize);
    let mut observer_reports: Vec<ObserverReport> = Vec::with_capacity(readers as usize);
    for res in outcomes {
        match res? {
            PeerOutcome::Writer(w) => writer_reports.push(w),
            PeerOutcome::Observer(o) => observer_reports.push(o),
            PeerOutcome::Verifier(_) => return Err("unexpected Verifier outcome during run".into()),
        }
    }
    writer_reports.sort_by_key(|w| w.writer_id);

    let expected_writers: Vec<ExpectedWriterState> = writer_reports
        .iter()
        .map(|w| ExpectedWriterState {
            writer_id: w.writer_id,
            total_acked_seq: w.total_acked_seq,
            maybe_unacked_seq: w.maybe_unacked_seq,
        })
        .collect();

    // Run fresh verifier peer process on a different host from the first writer.
    let (mut verifier_stream, _verifier_guard) = if let Some(ref remote_addrs) = cfg.remote_peers {
        let v_host = placement.verifier_host;
        let label = host_label(v_host);
        let stream = connect_remote_peer_stream(&remote_addrs[v_host], &label)?;
        (stream, None)
    } else {
        let (listener, driver_addr) = local_listener
            .as_ref()
            .ok_or("missing local control listener for verifier")?;
        let (guard, stream) = spawn_local_peer(self_exe, *driver_addr, listener)?;
        (stream, Some(guard))
    };

    let verifier_assign = PeerAssignment {
        service_addr: advertised_svc_addr,
        blob_dir: peer_blob_dir,
        run_id: cfg.run_id.clone(),
        volume_id,
        job_id: JobId::new(3, 1),
        role: PeerRole::Verifier { expected_writers },
        scenario,
        writer_count: writers,
        op_size_bytes: op_bytes,
        shared_inode,
        warmup_ms: 0,
        window_ms: 0,
    };
    send_ctrl(
        &mut verifier_stream,
        &CtrlMessage::Assign(Box::new(verifier_assign)),
    )?;
    match recv_ctrl(&mut verifier_stream)? {
        CtrlMessage::Ready { blob_kind } => {
            if blob_kind != cfg.blob_kind {
                return Err(format!(
                    "verifier blob backend mismatch: driver expects {}, verifier reported {}",
                    cfg.blob_kind.as_str(),
                    blob_kind.as_str()
                ));
            }
        }
        CtrlMessage::Error(e) => return Err(format!("verifier setup error: {e}")),
        other => return Err(format!("expected Ready from verifier, got {other:?}")),
    }
    send_ctrl(
        &mut verifier_stream,
        &CtrlMessage::Go {
            start_unix_ns: now_unix_ns(),
        },
    )?;
    let verifier_report = match recv_ctrl(&mut verifier_stream)? {
        CtrlMessage::Result(out) => match *out {
            PeerOutcome::Verifier(v) => v,
            other => return Err(format!("expected Verifier outcome, got {other:?}")),
        },
        CtrlMessage::Error(e) => return Err(format!("verifier error: {e}")),
        other => return Err(format!("expected Result from verifier, got {other:?}")),
    };
    drop(verifier_stream);
    drop(_verifier_guard);
    drop(admin);
    drop(service);
    if let Some(dir) = cleanup_remote_blob_dir {
        let _ = fs::remove_dir_all(&dir);
    }

    let window_secs = (window_ms as f64 / 1000.0).max(1e-6);
    let sampled_wall_secs =
        (actual_end_ns.saturating_sub(actual_start_ns) as f64 / 1_000_000_000.0).max(1e-6);

    let mut total_ops = 0u64;
    let mut total_bytes = 0u64;
    let mut min_w_ops = u64::MAX;
    let mut max_w_ops = 0u64;
    let mut max_wait_ns = 0u64;
    let mut w_cpu_sum = 0.0f64;
    let mut w_cpu_max = 0.0f64;
    let mut errors: BTreeMap<String, u64> = BTreeMap::new();
    let mut ack_map: HashMap<(u32, u64), u64> = HashMap::new();
    let mut lost_count = verifier_report.lost_count;
    let mut loss_details = verifier_report.details;

    for w in &writer_reports {
        total_ops += w.measured_ops;
        total_bytes += w.measured_bytes;
        min_w_ops = min_w_ops.min(w.measured_ops);
        max_w_ops = max_w_ops.max(w.measured_ops);
        max_wait_ns = max_wait_ns.max(w.max_op_wait_ns);
        let c = w.cpu_per_s;
        w_cpu_sum += c;
        w_cpu_max = w_cpu_max.max(c);
        for (k, &v) in &w.errors {
            *errors.entry(k.clone()).or_insert(0) += v;
        }
        if w.corrupt_reads > 0 {
            lost_count = lost_count.saturating_add(w.corrupt_reads);
            for d in &w.corrupt_details {
                if loss_details.len() < 20 {
                    loss_details.push(d.clone());
                }
            }
        }
        for &(seq, ack_ns) in &w.acks {
            ack_map.insert((w.writer_id, seq), ack_ns);
        }
    }
    if writer_reports.is_empty() {
        min_w_ops = 0;
    }

    let mut r_cpu_sum = 0.0f64;
    let mut r_cpu_max = 0.0f64;
    let mut skipped_records = 0u64;

    for obs in &observer_reports {
        let c = obs.cpu_per_s;
        r_cpu_sum += c;
        r_cpu_max = r_cpu_max.max(c);
        skipped_records = skipped_records.saturating_add(obs.skipped_records);
        for (k, &v) in &obs.errors {
            *errors.entry(k.clone()).or_insert(0) += v;
        }
        if obs.corrupt_records > 0 {
            lost_count = lost_count.saturating_add(obs.corrupt_records);
            for d in &obs.corrupt_details {
                if loss_details.len() < 20 {
                    loss_details.push(d.clone());
                }
            }
        }
    }

    let split_tto = split_tto_samples_by_host(&placement, &ack_map, &observer_reports);

    let svc_cpu_per_s = match (svc_cpu_start, svc_cpu_end) {
        (Some(s), Some(e)) => {
            (e.saturating_sub(s) as f64 / clock_ticks_per_sec()) / sampled_wall_secs
        }
        _ => 0.0,
    };
    let svc_write_bytes = match (svc_wr_start, svc_wr_end) {
        (Some(s), Some(e)) => e.saturating_sub(s),
        _ => 0,
    };
    let svc_write_mib_per_s = (svc_write_bytes as f64 / (1024.0 * 1024.0)) / sampled_wall_secs;
    let wal_commits_per_s = wal_end.saturating_sub(wal_start) as f64 / sampled_wall_secs;
    let fairness_ratio = if max_w_ops == 0 {
        1.0
    } else {
        min_w_ops as f64 / max_w_ops as f64
    };

    Ok(RepMetrics {
        ops_per_sec: total_ops as f64 / window_secs,
        mib_per_sec: (total_bytes as f64 / (1024.0 * 1024.0)) / window_secs,
        tto: summarize_tto_i64(&split_tto.primary_ns),
        same_tto: summarize_tto_i64(&split_tto.same_host_ns),
        skipped_records,
        min_writer_ops: min_w_ops,
        max_writer_ops: max_w_ops,
        fairness_ratio,
        starvation_max_wait_ms: max_wait_ns as f64 / 1_000_000.0,
        svc_cpu_per_s,
        writer_cpu_sum_per_s: w_cpu_sum,
        writer_cpu_max_per_s: w_cpu_max,
        reader_cpu_sum_per_s: r_cpu_sum,
        reader_cpu_max_per_s: r_cpu_max,
        svc_write_mib_per_s,
        wal_commits_per_s,
        errors,
        lost_count,
        loss_details,
    })
}

#[derive(Clone, Debug)]
struct PointSummary {
    w_label: String,
    r_label: String,
    size_label: String,
    ops_med: f64,
    ops_min: f64,
    ops_max: f64,
    mib_med: f64,
    tto_p50_med: f64,
    tto_p95_med: f64,
    tto_p99_med: f64,
    tto_p99_min: f64,
    tto_p99_max: f64,
    tto_max: f64,
    tto_samples_total: usize,
    same_tto_p50_med: f64,
    same_tto_p99_med: f64,
    same_tto_samples_total: usize,
    tto_neg_total: u64,
    skipped_total: u64,
    fair_min_ops: u64,
    fair_max_ops: u64,
    fair_ratio_med: f64,
    starve_max_ms: f64,
    svc_cpu_med: f64,
    w_cpu_sum_med: f64,
    w_cpu_max_med: f64,
    r_cpu_sum_med: f64,
    r_cpu_max_med: f64,
    svc_wr_mib_s_med: f64,
    wal_commits_s_med: f64,
    errors: BTreeMap<String, u64>,
    lost_total: u64,
    loss_details: Vec<String>,
}

fn aggregate_point(
    w_label: String,
    r_label: String,
    size_label: String,
    reps: &[RepMetrics],
) -> PointSummary {
    let ops: Vec<f64> = reps.iter().map(|r| r.ops_per_sec).collect();
    let mibs: Vec<f64> = reps.iter().map(|r| r.mib_per_sec).collect();
    let p50s: Vec<f64> = reps
        .iter()
        .filter(|r| r.tto.count > 0)
        .map(|r| r.tto.p50_ms)
        .collect();
    let p95s: Vec<f64> = reps
        .iter()
        .filter(|r| r.tto.count > 0)
        .map(|r| r.tto.p95_ms)
        .collect();
    let p99s: Vec<f64> = reps
        .iter()
        .filter(|r| r.tto.count > 0)
        .map(|r| r.tto.p99_ms)
        .collect();
    let same_p50s: Vec<f64> = reps
        .iter()
        .filter(|r| r.same_tto.count > 0)
        .map(|r| r.same_tto.p50_ms)
        .collect();
    let same_p99s: Vec<f64> = reps
        .iter()
        .filter(|r| r.same_tto.count > 0)
        .map(|r| r.same_tto.p99_ms)
        .collect();
    let ratios: Vec<f64> = reps.iter().map(|r| r.fairness_ratio).collect();
    let svc_cpus: Vec<f64> = reps.iter().map(|r| r.svc_cpu_per_s).collect();
    let w_sums: Vec<f64> = reps.iter().map(|r| r.writer_cpu_sum_per_s).collect();
    let w_maxs: Vec<f64> = reps.iter().map(|r| r.writer_cpu_max_per_s).collect();
    let r_sums: Vec<f64> = reps.iter().map(|r| r.reader_cpu_sum_per_s).collect();
    let r_maxs: Vec<f64> = reps.iter().map(|r| r.reader_cpu_max_per_s).collect();
    let wr_mib_s: Vec<f64> = reps.iter().map(|r| r.svc_write_mib_per_s).collect();
    let wal_cs: Vec<f64> = reps.iter().map(|r| r.wal_commits_per_s).collect();

    let tto_samples_total: usize = reps.iter().map(|r| r.tto.count).sum();
    let same_tto_samples_total: usize = reps.iter().map(|r| r.same_tto.count).sum();
    let tto_neg_total: u64 = reps.iter().map(|r| r.tto.neg_count).sum();
    let skipped_total: u64 = reps.iter().map(|r| r.skipped_records).sum();

    let ops_med = median_f64(&ops);
    let (ops_min, ops_max) = min_max_f64(&ops);
    let tto_p99_med = median_f64(&p99s);
    let (tto_p99_min, tto_p99_max) = min_max_f64(&p99s);
    let tto_max = reps
        .iter()
        .filter(|r| r.tto.count > 0)
        .map(|r| r.tto.max_ms)
        .reduce(f64::max)
        .unwrap_or(0.0);

    // Pick min/max writer ops from the repetition closest to median fairness ratio.
    let fair_ratio_med = median_f64(&ratios);
    let fair_rep = reps
        .iter()
        .min_by(|a, b| {
            (a.fairness_ratio - fair_ratio_med)
                .abs()
                .total_cmp(&(b.fairness_ratio - fair_ratio_med).abs())
        })
        .expect("at least one rep");

    let mut errors: BTreeMap<String, u64> = BTreeMap::new();
    let mut lost_total = 0u64;
    let mut loss_details = Vec::new();

    for r in reps {
        for (k, &v) in &r.errors {
            *errors.entry(k.clone()).or_insert(0) += v;
        }
        lost_total = lost_total.saturating_add(r.lost_count);
        for d in &r.loss_details {
            if loss_details.len() < 20 {
                loss_details.push(d.clone());
            }
        }
    }

    PointSummary {
        w_label,
        r_label,
        size_label,
        ops_med,
        ops_min,
        ops_max,
        mib_med: median_f64(&mibs),
        tto_p50_med: median_f64(&p50s),
        tto_p95_med: median_f64(&p95s),
        tto_p99_med,
        tto_p99_min,
        tto_p99_max,
        tto_max,
        tto_samples_total,
        same_tto_p50_med: median_f64(&same_p50s),
        same_tto_p99_med: median_f64(&same_p99s),
        same_tto_samples_total,
        tto_neg_total,
        skipped_total,
        fair_min_ops: fair_rep.min_writer_ops,
        fair_max_ops: fair_rep.max_writer_ops,
        fair_ratio_med,
        starve_max_ms: reps
            .iter()
            .map(|r| r.starvation_max_wait_ms)
            .fold(0.0f64, f64::max),
        svc_cpu_med: median_f64(&svc_cpus),
        w_cpu_sum_med: median_f64(&w_sums),
        w_cpu_max_med: median_f64(&w_maxs),
        r_cpu_sum_med: median_f64(&r_sums),
        r_cpu_max_med: median_f64(&r_maxs),
        svc_wr_mib_s_med: median_f64(&wr_mib_s),
        wal_commits_s_med: median_f64(&wal_cs),
        errors,
        lost_total,
        loss_details,
    }
}

fn print_table_header(scenario: ScenarioKind, multi_host: bool) {
    println!();
    println!(
        "=== Scenario: {} (publication point: {}) ===",
        scenario.name(),
        scenario.publication_point()
    );
    if multi_host {
        println!(
            "{:<13} {:<8} {:<6} {:>5} {:>5} | {:<27} {:>7} | {:<38} {:<15} {:>7} {:>8} | {:<18} {:>9} | {:>7} {:<11} {:<11} {:>9} {:>9} | {:>6} {:<10}",
            "path",
            "blob",
            "size",
            "W",
            "R",
            "ops/s med [min..max]",
            "MiB/s",
            "tto_ms p50/p95/p99[min..max]/max",
            "same_p50/p99",
            "neg_tto",
            "skipped",
            "fair min..max(rat)",
            "starve_ms",
            "svc_cpu",
            "w_cpu(s/m)",
            "r_cpu(s/m)",
            "svc_wrM/s",
            "wal_c/s",
            "errs",
            "status"
        );
        println!("{}", "-".repeat(249));
    } else {
        println!(
            "{:<13} {:<8} {:<6} {:>5} {:>5} | {:<27} {:>7} | {:<38} {:>7} {:>8} | {:<18} {:>9} | {:>7} {:<11} {:<11} {:>9} {:>9} | {:>6} {:<10}",
            "path",
            "blob",
            "size",
            "W",
            "R",
            "ops/s med [min..max]",
            "MiB/s",
            "tto_ms p50/p95/p99[min..max]/max",
            "neg_tto",
            "skipped",
            "fair min..max(rat)",
            "starve_ms",
            "svc_cpu",
            "w_cpu(s/m)",
            "r_cpu(s/m)",
            "svc_wrM/s",
            "wal_c/s",
            "errs",
            "status"
        );
        println!("{}", "-".repeat(233));
    }
}

fn print_point_row(
    path_tag: &str,
    blob_tag: &str,
    p: &PointSummary,
    plateau: bool,
    multi_host: bool,
) {
    let ops_str = format!(
        "{:>8.1} [{:>7.1}..{:>7.1}]",
        p.ops_med, p.ops_min, p.ops_max
    );
    let tto_str = if p.tto_samples_total == 0 {
        format!("{:<38}", "n/a (0 observed)")
    } else {
        format!(
            "{:.2}/{:.2}/{:.2}[{:.2}..{:.2}]/{:.2}",
            p.tto_p50_med, p.tto_p95_med, p.tto_p99_med, p.tto_p99_min, p.tto_p99_max, p.tto_max
        )
    };
    let same_tto_str = if p.same_tto_samples_total == 0 {
        String::from("n/a")
    } else {
        format!("{:.2}/{:.2}", p.same_tto_p50_med, p.same_tto_p99_med)
    };
    let fair_str = format!(
        "{}..{}({:.2})",
        p.fair_min_ops, p.fair_max_ops, p.fair_ratio_med
    );
    let w_cpu_str = format!("{:.2}/{:.2}", p.w_cpu_sum_med, p.w_cpu_max_med);
    let r_cpu_str = format!("{:.2}/{:.2}", p.r_cpu_sum_med, p.r_cpu_max_med);
    let err_total: u64 = p.errors.values().sum();
    let status = match (p.lost_total == 0, plateau) {
        (true, false) => String::from("OK"),
        (true, true) => String::from("plateau"),
        (false, false) => format!("LOST={}", p.lost_total),
        (false, true) => format!("LOST={},plateau", p.lost_total),
    };

    if multi_host {
        println!(
            "{:<13} {:<8} {:<6} {:>5} {:>5} | {:<27} {:>7.2} | {:<38} {:<15} {:>7} {:>8} | {:<18} {:>9.2} | {:>7.2} {:<11} {:<11} {:>9.2} {:>9.1} | {:>6} {:<10}",
            path_tag,
            blob_tag,
            p.size_label,
            p.w_label,
            p.r_label,
            ops_str,
            p.mib_med,
            tto_str,
            same_tto_str,
            p.tto_neg_total,
            p.skipped_total,
            fair_str,
            p.starve_max_ms,
            p.svc_cpu_med,
            w_cpu_str,
            r_cpu_str,
            p.svc_wr_mib_s_med,
            p.wal_commits_s_med,
            err_total,
            status
        );
    } else {
        println!(
            "{:<13} {:<8} {:<6} {:>5} {:>5} | {:<27} {:>7.2} | {:<38} {:>7} {:>8} | {:<18} {:>9.2} | {:>7.2} {:<11} {:<11} {:>9.2} {:>9.1} | {:>6} {:<10}",
            path_tag,
            blob_tag,
            p.size_label,
            p.w_label,
            p.r_label,
            ops_str,
            p.mib_med,
            tto_str,
            p.tto_neg_total,
            p.skipped_total,
            fair_str,
            p.starve_max_ms,
            p.svc_cpu_med,
            w_cpu_str,
            r_cpu_str,
            p.svc_wr_mib_s_med,
            p.wal_commits_s_med,
            err_total,
            status
        );
    }

    if err_total > 0 {
        let parts: Vec<String> = p.errors.iter().map(|(k, v)| format!("{k}={v}")).collect();
        println!("  [errors: {}]", parts.join(", "));
    }
    if p.lost_total > 0 {
        for d in &p.loss_details {
            println!("  [LOSS DETAIL] {d}");
        }
    }
    let _ = io::stdout().flush();
}

fn run_point(
    cfg: &DriverConfig,
    vol_bin: &Path,
    self_exe: &Path,
    spec: PointSpec,
) -> Result<PointSummary, String> {
    let mut reps = Vec::with_capacity(cfg.reps);
    for rep_idx in 0..cfg.reps {
        reps.push(run_one_rep(cfg, vol_bin, self_exe, spec, rep_idx)?);
    }
    let num_hosts = cfg.remote_peers.as_ref().map_or(1, Vec::len);
    let placement = plan_host_placement(num_hosts, spec.writers, spec.readers);
    Ok(aggregate_point(
        format_host_counts(&placement.writers_per_host),
        format_host_counts(&placement.readers_per_host),
        spec.scenario.size_label(spec.op_bytes),
        &reps,
    ))
}

fn format_clock_offsets(offsets: &[(String, ClockOffsetSample)]) -> String {
    offsets
        .iter()
        .map(|(h, s)| {
            format!(
                "{h}={:+.1} ± {:.1} us",
                s.offset_ns as f64 / 1_000.0,
                s.uncertainty_ns as f64 / 1_000.0
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn measure_remote_clock_offsets(
    remote_addrs: &[String],
) -> Result<Vec<(String, ClockOffsetSample)>, String> {
    let mut out = Vec::with_capacity(remote_addrs.len());
    for (idx, addr) in remote_addrs.iter().enumerate() {
        let label = host_label(idx);
        let mut stream = connect_remote_peer_stream(addr, &label)?;
        let sample = measure_clock_offset(&mut stream, 10)?;
        out.push((label, sample));
    }
    Ok(out)
}

struct S3RunCleanupGuard {
    run_id: String,
    enabled: bool,
}

impl S3RunCleanupGuard {
    fn new(run_id: String, enabled: bool) -> Self {
        Self { run_id, enabled }
    }

    fn cleanup_now(&mut self) {
        if !self.enabled {
            return;
        }
        self.enabled = false;
        match open_s3_store_from_env(&self.run_id) {
            Ok(Some(store)) => match delete_s3_run_keys(&store, &self.run_id) {
                Ok(n) => println!("S3 cleanup:        deleted {n} object(s) under run prefix"),
                Err(e) => println!("S3 cleanup:        FAILED ({e})"),
            },
            Ok(None) => println!("S3 cleanup:        SKIPPED (S3 environment not configured)"),
            Err(e) => println!("S3 cleanup:        FAILED ({e})"),
        }
        let _ = io::stdout().flush();
    }
}

impl Drop for S3RunCleanupGuard {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

fn run_driver_inner(
    cfg: &DriverConfig,
    vol_bin: &Path,
    discovery_method: &str,
    self_exe: &Path,
    storage_label: &str,
    start_clock_offsets: &[(String, ClockOffsetSample)],
) -> Result<bool, String> {
    let num_hosts = cfg.remote_peers.as_ref().map_or(1, Vec::len);
    let multi_host = num_hosts >= 2;
    let path_tag = format!("lib-tcp-{num_hosts}host");
    let blob_tag = cfg.blob_kind.as_str();
    let mode_label = match (cfg.remote_peers.is_some(), cfg.quick) {
        (true, true) => "quick (remote-peers)",
        (true, false) => "remote-peers",
        (false, true) => "quick (local loopback)",
        (false, false) => "default (local loopback)",
    };

    println!(
        "========================================================================================================================"
    );
    println!("rvisor-infra-volume Shared Volume Saturation Benchmark");
    println!(
        "========================================================================================================================"
    );
    println!("Mode:              {mode_label}");
    println!(
        "Path ({path_tag}): SharedVolumeMount (crates/rvisor-warden-volume) in separate peer processes, each with its own job id, against one real rvisor-infra-volume process over TCP, with extent data in a blob store all peers share"
    );
    println!(
        "Service binary:    {} ({discovery_method})",
        vol_bin
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("rvisor-infra-volume"),
    );
    println!(
        "Blob store:        {}",
        match cfg.blob_kind {
            BlobKind::S3 => {
                "s3 (peers read/write extent blobs via S3Store under per-run prefix; volume service uses an empty local --blob-dir and never reads extent blobs in these scenarios)"
            }
            BlobKind::LocalDir => "localdir (LocalDirStore extent blobs)",
        }
    );
    println!("Service log:       {storage_label}");
    println!("Durability mode:   rvisor-infra-volume default (LocalWalVolumeLog fdatasync)");
    println!(
        "Log commit stats:  VolumeRequest::GetVolumeInfo.log_index delta (wal_c/s = WAL commits/s)"
    );
    if start_clock_offsets.is_empty() {
        println!(
            "Clock model:       single host (writers and observers read the same host wall clock)"
        );
    } else {
        println!(
            "Clock model:       remote peers (uncorrected wall clocks in tto_ms; start offset peer-driver: {}; end offset measured at finish)",
            format_clock_offsets(start_clock_offsets)
        );
    }
    println!(
        "TTO sampling:      head-polling per writer (cheapest metadata/header check skips to the newest published record; only records first seen while polling at the head are timed; skipped records are counted in skipped across all reps, not timed)"
    );
    if multi_host {
        println!(
            "TTO scope:         cross-host only (writer_host != observer_host) in tto_ms and neg_tto; same-host p50/p99 in same_p50/p99. For R=1 with W>=2, writers on the observer's host (hostB) have no cross-host observer (see W and R per-host counts)"
        );
    } else {
        println!("TTO scope:         single host (all writer-observer pairs share one host)");
    }
    println!(
        "Negative TTO:      close and unlock publish extents before releasing the lease or lock in a second RPC, so a READ_ONLY observer can read a record before the writer's call returns; neg_tto counts negative values from that ordering or cross-host clock offset"
    );
    println!(
        "Verification:      post-point verifier checks whole-body checksums on every acknowledged record (4 KiB pages: all 4096 B; large files: every 1 MiB chunk with per-chunk index and whole-chunk checksum; subpage slots and counter: all bytes); corrupt writer reads under the lock fail verification"
    );
    println!(
        "Window / reps:     {:.2} s warmup + {:.2} s measured window, {} rep(s) per point, max-writers={}{}",
        cfg.warmup_secs,
        cfg.seconds,
        cfg.reps,
        cfg.max_writers,
        if cfg.sweep_all { ", sweep=all" } else { "" }
    );
    println!(
        "Publication pts:   disjoint_files(small)=fsync, disjoint_files(large)=close, hot_file_disjoint_extents=fsync, hot_extent_subpage=fsync, locked_counter=unlock, lease_handoff=close"
    );
    println!(
        "========================================================================================================================"
    );
    let _ = io::stdout().flush();

    let scenarios: Vec<ScenarioKind> = match cfg.scenario_filter {
        Some(sc) => vec![sc],
        None => ScenarioKind::ALL.to_vec(),
    };

    let mut failed_points: Vec<String> = Vec::new();

    for scenario in scenarios {
        let op_bytes = scenario.default_op_bytes(cfg.quick);
        print_table_header(scenario, multi_host);

        let w_candidates: Vec<u32> = if cfg.quick {
            [1u32, 2]
                .into_iter()
                .filter(|&w| w <= cfg.max_writers)
                .collect()
        } else {
            FULL_WRITER_SWEEP
                .into_iter()
                .filter(|&w| w <= cfg.max_writers)
                .collect()
        };
        let base_r: u32 = if cfg.quick { 1 } else { 2 };

        let mut prev_w: Option<(u32, f64)> = None;
        let mut best_w: (u32, f64) = (1, -1.0);
        let mut plateau_marked = false;

        for w in w_candidates {
            let spec = PointSpec {
                scenario,
                writers: w,
                readers: base_r,
                op_bytes,
            };
            let summary = run_point(cfg, vol_bin, self_exe, spec)?;
            let hits_stopping_rule = !cfg.quick
                && !plateau_marked
                && prev_w.is_some_and(|(_, prev_ops)| summary.ops_med < prev_ops * 1.05);
            let mark_plateau = cfg.sweep_all && hits_stopping_rule;
            if mark_plateau {
                plateau_marked = true;
            }
            print_point_row(&path_tag, blob_tag, &summary, mark_plateau, multi_host);
            if summary.lost_total > 0 {
                failed_points.push(format!(
                    "{} W={} R={}: LOST={}",
                    scenario.name(),
                    w,
                    base_r,
                    summary.lost_total
                ));
            }
            if summary.ops_med > best_w.1 {
                best_w = (w, summary.ops_med);
            }
            if !cfg.sweep_all
                && hits_stopping_rule
                && let Some((pw, prev_ops)) = prev_w
            {
                println!(
                    "  [sweep stopped: W={w} median {:.1} ops/s is not >= 5% above W={pw} ({:.1} ops/s); best W={}]",
                    summary.ops_med, prev_ops, best_w.0
                );
                let _ = io::stdout().flush();
                break;
            }
            prev_w = Some((w, summary.ops_med));
        }

        if !cfg.quick {
            println!("  --- reader sweep at best W={} ---", best_w.0);
            for r in FULL_READER_SWEEP {
                let spec = PointSpec {
                    scenario,
                    writers: best_w.0,
                    readers: r,
                    op_bytes,
                };
                let summary = run_point(cfg, vol_bin, self_exe, spec)?;
                print_point_row(&path_tag, blob_tag, &summary, false, multi_host);
                if summary.lost_total > 0 {
                    failed_points.push(format!(
                        "{} W={} R={}: LOST={}",
                        scenario.name(),
                        best_w.0,
                        r,
                        summary.lost_total
                    ));
                }
            }
        }
    }

    println!();
    if failed_points.is_empty() {
        println!("VERIFICATION: ALL POINTS PASSED (0 lost acknowledged writes).");
        Ok(true)
    } else {
        println!(
            "VERIFICATION FAILED ({} point(s) with lost/corrupt writes):",
            failed_points.len()
        );
        for fp in &failed_points {
            println!("  - {fp}");
        }
        Ok(false)
    }
}

fn run_driver(cfg: DriverConfig) -> Result<bool, String> {
    let (vol_bin, discovery_method) = discover_volume_binary()?;
    let self_exe = env::current_exe().map_err(|e| format!("current_exe: {e}"))?;

    let probe_state_dir = match &cfg.state_dir {
        Some(dir) => {
            fs::create_dir_all(dir).map_err(|e| format!("create --state-dir: {e}"))?;
            dir.clone()
        }
        None => env::temp_dir(),
    };
    let storage_label = detect_storage_label(&probe_state_dir);

    let start_clock_offsets = match cfg.remote_peers {
        Some(ref remote_addrs) => measure_remote_clock_offsets(remote_addrs)?,
        None => Vec::new(),
    };

    // Guard ensures per-run S3 objects under `<prefix><run-id>/` are cleaned up even if the run
    // fails partway after peers have written objects.
    let mut s3_cleanup = S3RunCleanupGuard::new(cfg.run_id.clone(), cfg.blob_kind == BlobKind::S3);

    let res = run_driver_inner(
        &cfg,
        &vol_bin,
        discovery_method,
        &self_exe,
        &storage_label,
        &start_clock_offsets,
    );

    if let Some(ref remote_addrs) = cfg.remote_peers {
        println!(
            "Clock offset start: {}",
            format_clock_offsets(&start_clock_offsets)
        );
        match measure_remote_clock_offsets(remote_addrs) {
            Ok(end_offsets) => {
                println!("Clock offset end:   {}", format_clock_offsets(&end_offsets));
            }
            Err(e) => {
                println!("Clock offset end:   FAILED ({e})");
            }
        }
        let _ = io::stdout().flush();
    }

    s3_cleanup.cleanup_now();
    res
}

fn main() {
    let mode = match parse_cli() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("volume_saturation: {e}");
            std::process::exit(2);
        }
    };

    let res = match mode {
        CliMode::Driver(cfg) => run_driver(cfg),
        CliMode::PeerConnect(addr) => run_peer_connect(&addr).map(|()| true),
        CliMode::PeerListen(addr) => run_peer_listen(&addr).map(|()| true),
    };

    match res {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("volume_saturation error: {e}");
            std::process::exit(1);
        }
    }
}
