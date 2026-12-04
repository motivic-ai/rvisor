#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! `rvisor local smoke|up --worker real`: real `rvisor-worker` + `rvisor-warden` booting the
//! musl `spinloop` fixture seeded into a fresh blob dir.
//!
//! Skips when the sibling binaries or `cargo xtask fixtures` output are missing, unless
//! `RVISOR_REQUIRE_REAL_WORKER=1` (set in CI) turns the skip into a failure.

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor::json::parse_json;

const FIXTURE_SUBDIR: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-linux-musl"
} else {
    "x86_64-linux-musl"
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-real-worker-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Stack children lead their own process groups, so only `rvisor`'s own Drop reaps them:
/// SIGTERM the exact PID first and SIGKILL only after a bounded wait.
struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .stderr(Stdio::null())
                .status();
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
                thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `<target>/<profile>` holding the real binaries, or `None` (skip) when anything is missing.
fn real_bin_dir() -> Option<PathBuf> {
    let rvisor = Path::new(env!("CARGO_BIN_EXE_rvisor"));
    let bin_dir = rvisor.parent()?.to_path_buf();
    let missing: Vec<String> = [
        "rvisor-infra-scheduler",
        "rvisor-infra-api",
        "rvisor-worker",
        "rvisor-warden",
    ]
    .iter()
    .map(|b| bin_dir.join(b))
    .chain(
        bin_dir
            .parent()
            .map(|t| t.join("fixtures").join(FIXTURE_SUBDIR).join("spinloop")),
    )
    .filter(|p| !p.is_file())
    .map(|p| p.display().to_string())
    .collect();
    if missing.is_empty() {
        return Some(bin_dir);
    }
    let msg = format!(
        "real-worker local stack prerequisites missing ({}); build them with \
         `cargo build --bin rvisor-infra-scheduler --bin rvisor-infra-api --bin rvisor-worker --bin rvisor-warden && cargo xtask fixtures`",
        missing.join(", ")
    );
    assert!(
        std::env::var_os("RVISOR_REQUIRE_REAL_WORKER").is_none(),
        "{msg}"
    );
    eprintln!("skipping: {msg}");
    None
}

fn descendants(root: u32) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    let mut queue = vec![root];
    while let Some(pid) = queue.pop() {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let text = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            for child in text.split_whitespace().filter_map(|t| t.parse().ok()) {
                if out.insert(child) {
                    queue.push(child);
                }
            }
        }
    }
    out
}

fn is_alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        s.rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z'))
    })
}

#[test]
fn local_smoke_real_worker_boots_guest_and_sigterm_exits_zero() {
    let Some(bin_dir) = real_bin_dir() else {
        return;
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor"))
        .args([
            "--json", "local", "smoke", "--mode", "real", "--worker", "real",
        ])
        .arg("--bin-dir")
        .arg(&bin_dir)
        .args(["--startup-timeout", "20000ms"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor local smoke");
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_string(&mut text);
            }
            text
        })
    };
    let out_reader = read(child.stdout.take().map(|p| Box::new(p) as _));
    let err_reader = read(child.stderr.take().map(|p| Box::new(p) as _));
    let mut guard = ChildGuard(Some(child));
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(st) = guard.0.as_mut().unwrap().try_wait().expect("try_wait") {
            guard.0 = None;
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "rvisor local smoke ran past 120 s"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let stdout = out_reader.join().unwrap();
    assert!(
        status.success(),
        "smoke failed ({status}): {stdout}\n{}",
        err_reader.join().unwrap()
    );
    let report = parse_json(stdout.trim()).expect("smoke JSON");
    let obj = report.as_object().expect("smoke JSON object");
    let field = |k: &str| {
        obj.get(k)
            .unwrap_or_else(|| panic!("missing `{k}`: {stdout}"))
    };
    assert_eq!(field("ok").as_bool(), Some(true));
    assert_eq!(field("simulator").as_bool(), Some(false));
    assert_eq!(field("guest").as_str(), Some("spinloop"));
    assert_eq!(field("exit_code").as_i64(), Some(0));
    assert_eq!(field("exit_count").as_u64(), Some(1));
    let ready_us = field("create_to_ready_us")
        .as_u64()
        .expect("create_to_ready_us");
    let exit_us = field("terminate_to_exit_us")
        .as_u64()
        .expect("terminate_to_exit_us");
    println!(
        "[real-worker smoke] create_to_ready_ms={:.2} terminate_to_exit_ms={:.2} sigterm_retried={}",
        ready_us as f64 / 1000.0,
        exit_us as f64 / 1000.0,
        field("sigterm_retried").as_bool().expect("sigterm_retried")
    );
}

type StackEnv = std::collections::BTreeMap<String, String>;

/// `rvisor local up --worker real` in `tmp`, with the `KEY=value` lines of its banner.
fn local_up_real(bin_dir: &Path, tmp: &TempDir) -> (ChildGuard, StackEnv) {
    local_up_real_with_args(bin_dir, tmp, &[])
}

fn local_up_real_with_args(
    bin_dir: &Path,
    tmp: &TempDir,
    extra_args: &[&str],
) -> (ChildGuard, StackEnv) {
    let env_file = tmp.0.join("stack.env");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor"))
        .args(["local", "up", "--mode", "real", "--worker", "real"])
        .args(extra_args)
        .arg("--bin-dir")
        .arg(bin_dir)
        .arg("--state-dir")
        .arg(tmp.0.join("state"))
        .arg("--env-file")
        .arg(&env_file)
        .args(["--startup-timeout", "20000ms"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor local up");
    let stdout = child.stdout.take().expect("stdout");
    let guard = ChildGuard(Some(child));

    let mut env = StackEnv::new();
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("read banner");
        if let Some((k, v)) = line.split_once('=') {
            env.insert(k.to_owned(), v.to_owned());
        }
        if env.contains_key("RVISOR_IMAGE_DIGEST") {
            break;
        }
    }
    let env_text = fs::read_to_string(&env_file).expect("env file");
    for key in [
        "RVISOR_API_URL",
        "RVISOR_SPEC_DIGEST",
        "RVISOR_IMAGE_DIGEST",
    ] {
        assert!(
            env_text.contains(&format!("{key}={}", env[key])),
            "{key} missing from env file: {env_text}"
        );
    }
    (guard, env)
}

fn create_running_guest(env: &StackEnv) {
    let created = Command::new(env!("CARGO_BIN_EXE_rvisor"))
        .env("RVISOR_API_URL", &env["RVISOR_API_URL"])
        .args(["--json", "sandbox", "create", "--wait"])
        .args(["--spec-digest", &env["RVISOR_SPEC_DIGEST"]])
        .args(["--image-digest", &env["RVISOR_IMAGE_DIGEST"]])
        .output()
        .expect("run rvisor create");
    let created_text = String::from_utf8_lossy(&created.stdout);
    assert!(created.status.success(), "create failed: {created_text}");
    let state = parse_json(created_text.trim())
        .ok()
        .and_then(|v| v.as_object()?.get("state")?.as_str().map(str::to_owned));
    assert_eq!(state.as_deref(), Some("running"), "{created_text}");
}

/// Issue 393: the scheduler never renews the worker's lease, so a stack on the default 30 s lease
/// stops placing creates 25 s after it starts.
#[test]
fn local_up_real_worker_places_a_create_after_the_default_lease() {
    if std::env::var_os("RVISOR_REQUIRE_REAL_WORKER").is_none() {
        eprintln!("skipping: takes 31 s; runs with RVISOR_REQUIRE_REAL_WORKER=1");
        return;
    }
    let Some(bin_dir) = real_bin_dir() else {
        return;
    };
    let tmp = TempDir::new("lease");
    let (_guard, env) = local_up_real(&bin_dir, &tmp);
    create_running_guest(&env);
    thread::sleep(Duration::from_secs(31));
    create_running_guest(&env);
}

#[test]
fn local_up_real_worker_sigterm_reaps_running_wardens() {
    let Some(bin_dir) = real_bin_dir() else {
        return;
    };
    let tmp = TempDir::new("up");
    let (mut guard, env) = local_up_real(&bin_dir, &tmp);
    let rvisor_pid = guard.0.as_ref().unwrap().id();
    create_running_guest(&env);

    let tree = descendants(rvisor_pid);
    let wardens = tree
        .iter()
        .filter(|p| {
            fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.trim() == "rvisor-warden")
        })
        .count();
    assert!(wardens > 0, "no rvisor-warden under the stack: {tree:?}");

    let status = Command::new("kill")
        .args(["-TERM", &rvisor_pid.to_string()])
        .status()
        .expect("kill -TERM by exact PID");
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    let exit = loop {
        if let Some(st) = guard.0.as_mut().unwrap().try_wait().expect("try_wait") {
            guard.0 = None;
            break st;
        }
        assert!(Instant::now() < deadline, "rvisor local up ignored SIGTERM");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(exit.success(), "rvisor local up exited with {exit}");

    let deadline = Instant::now() + Duration::from_secs(2);
    while tree.iter().any(|&p| is_alive(p)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let leaked: Vec<u32> = tree.into_iter().filter(|&p| is_alive(p)).collect();
    assert!(
        leaked.is_empty(),
        "processes leaked after SIGTERM: {leaked:?}"
    );
}

fn proc_cmdline(pid: u32) -> Option<Vec<String>> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    (!args.is_empty()).then_some(args)
}

fn find_descendant_cmdlines(root: u32, comm: &str) -> Vec<Vec<String>> {
    descendants(root)
        .into_iter()
        .filter(|pid| {
            fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == comm)
        })
        .filter_map(proc_cmdline)
        .collect()
}

#[test]
fn local_smoke_real_worker_no_net_succeeds() {
    let Some(bin_dir) = real_bin_dir() else {
        return;
    };
    let output = Command::new(env!("CARGO_BIN_EXE_rvisor"))
        .args([
            "--json", "local", "smoke", "--mode", "real", "--worker", "real", "--no-net",
        ])
        .arg("--bin-dir")
        .arg(&bin_dir)
        .args(["--startup-timeout", "20000ms"])
        .output()
        .expect("run rvisor local smoke --no-net");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "smoke --no-net failed ({}): {stdout}\n{stderr}",
        output.status
    );
    let report = parse_json(stdout.trim()).expect("smoke JSON");
    let obj = report.as_object().expect("smoke JSON object");
    assert_eq!(obj.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(obj.get("simulator").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(obj.get("exit_code").and_then(|v| v.as_i64()), Some(0));
    assert_eq!(obj.get("exit_count").and_then(|v| v.as_u64()), Some(1));
}

#[test]
fn local_up_real_worker_enables_net_and_host_uplink_by_default_and_respects_no_net() {
    let Some(bin_dir) = real_bin_dir() else {
        return;
    };

    // 1. Default `--worker real`: spawns rvisor-worker with `--net --egress-uplink host`,
    //    and the worker attaches a NIC socket (`--nic-socket`) to spawned wardens.
    {
        let tmp = TempDir::new("net-default");
        let (guard, env) = local_up_real(&bin_dir, &tmp);
        let rvisor_pid = guard.0.as_ref().unwrap().id();
        create_running_guest(&env);

        let workers = find_descendant_cmdlines(rvisor_pid, "rvisor-worker");
        assert!(
            !workers.is_empty(),
            "expected a live rvisor-worker descendant"
        );
        for cmdline in &workers {
            assert!(
                cmdline
                    .windows(3)
                    .any(|w| w == ["--net", "--egress-uplink", "host"]),
                "expected default rvisor-worker to receive `--net --egress-uplink host`, got {cmdline:?}"
            );
        }

        let wardens = find_descendant_cmdlines(rvisor_pid, "rvisor-warden");
        assert!(
            !wardens.is_empty(),
            "expected a live rvisor-warden descendant"
        );
        assert!(
            wardens
                .iter()
                .all(|cmdline| cmdline.iter().any(|a| a == "--nic-socket")),
            "expected rvisor-warden to receive `--nic-socket` when worker networking is enabled, got {wardens:?}"
        );
    }

    // 2. Opt-out `--no-net`: omits `--net` and `--egress-uplink` from rvisor-worker,
    //    and wardens are spawned without `--nic-socket`.
    {
        let tmp = TempDir::new("no-net");
        let (guard, env) = local_up_real_with_args(&bin_dir, &tmp, &["--no-net"]);
        let rvisor_pid = guard.0.as_ref().unwrap().id();
        create_running_guest(&env);

        let workers = find_descendant_cmdlines(rvisor_pid, "rvisor-worker");
        assert!(
            !workers.is_empty(),
            "expected a live rvisor-worker descendant"
        );
        for cmdline in &workers {
            assert!(
                !cmdline.iter().any(|a| a == "--net"),
                "expected `--no-net` to omit `--net`, got {cmdline:?}"
            );
            assert!(
                !cmdline.iter().any(|a| a.starts_with("--egress-uplink")),
                "expected `--no-net` to omit `--egress-uplink`, got {cmdline:?}"
            );
        }

        let wardens = find_descendant_cmdlines(rvisor_pid, "rvisor-warden");
        assert!(
            !wardens.is_empty(),
            "expected a live rvisor-warden descendant"
        );
        assert!(
            wardens
                .iter()
                .all(|cmdline| !cmdline.iter().any(|a| a == "--nic-socket")),
            "expected rvisor-warden to omit `--nic-socket` with `--no-net`, got {wardens:?}"
        );
    }
}

fn flag_value<'a>(cmdline: &'a [String], flag: &str) -> Option<&'a str> {
    cmdline
        .windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

#[test]
fn local_up_real_worker_wires_data_socket_to_worker_and_warden() {
    let Some(bin_dir) = real_bin_dir() else {
        return;
    };
    if !bin_dir.join("rvisor-infra-data").is_file() {
        let msg = format!(
            "rvisor-infra-data binary missing in {}; build with `cargo build --bin rvisor-infra-data`",
            bin_dir.display()
        );
        assert!(
            std::env::var_os("RVISOR_REQUIRE_REAL_WORKER").is_none(),
            "{msg}"
        );
        eprintln!("skipping: {msg}");
        return;
    }

    let tmp = TempDir::new("data-socket");
    let sock_path: PathBuf;
    {
        let (guard, env) = local_up_real(&bin_dir, &tmp);
        let rvisor_pid = guard.0.as_ref().unwrap().id();
        assert!(
            env.contains_key("RVISOR_DATA_URL"),
            "expected RVISOR_DATA_URL in local up env, got {env:?}"
        );

        create_running_guest(&env);

        let workers = find_descendant_cmdlines(rvisor_pid, "rvisor-worker");
        assert!(
            !workers.is_empty(),
            "expected a live rvisor-worker descendant"
        );
        let worker_sock = flag_value(&workers[0], "--data-socket").unwrap_or_else(|| {
            panic!(
                "expected rvisor-worker to receive `--data-socket <path>`, got {:?}",
                workers[0]
            )
        });
        sock_path = PathBuf::from(worker_sock);
        assert!(
            sock_path.exists(),
            "expected bridged data Unix socket {} to exist",
            sock_path.display()
        );

        let wardens = find_descendant_cmdlines(rvisor_pid, "rvisor-warden");
        assert!(
            !wardens.is_empty(),
            "expected a live rvisor-warden descendant"
        );
        for cmdline in &wardens {
            assert_eq!(
                flag_value(cmdline, "--data-socket"),
                Some(worker_sock),
                "expected rvisor-warden to receive `--data-socket {worker_sock}`, got {cmdline:?}"
            );
            assert_eq!(
                flag_value(cmdline, "--data-namespace"),
                Some("tenant-1"),
                "expected rvisor-warden to receive `--data-namespace tenant-1`, got {cmdline:?}"
            );
        }

        // Prove the bridged Unix socket speaks live RVDT v2 to the spawned `rvisor-infra-data`.
        let mut stream = UnixStream::connect(&sock_path).expect("connect bridged data Unix socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set write timeout");

        // RVDT v2 PING frame: <4sHHHHQI header + 8-byte u64 nonce payload.
        let nonce: u64 = 0xCAFE_BABE_1234_5678;
        let mut ping = [0u8; 32];
        ping[0..4].copy_from_slice(b"RVDT");
        ping[4..6].copy_from_slice(&2u16.to_le_bytes());
        ping[6..8].copy_from_slice(&0u16.to_le_bytes());
        ping[8..10].copy_from_slice(&0x0002u16.to_le_bytes());
        ping[10..12].copy_from_slice(&0u16.to_le_bytes());
        ping[12..20].copy_from_slice(&7u64.to_le_bytes());
        ping[20..24].copy_from_slice(&8u32.to_le_bytes());
        ping[24..32].copy_from_slice(&nonce.to_le_bytes());
        stream.write_all(&ping).expect("write RVDT PING");

        let mut hdr = [0u8; 24];
        stream.read_exact(&mut hdr).expect("read RVDT PING reply");
        assert_eq!(&hdr[0..4], b"RVDT", "unexpected RVDT magic in reply");
        let version = u16::from_le_bytes([hdr[4], hdr[5]]);
        let flags = u16::from_le_bytes([hdr[6], hdr[7]]);
        let opcode = u16::from_le_bytes([hdr[8], hdr[9]]);
        let status = u16::from_le_bytes([hdr[10], hdr[11]]);
        let stream_id = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
        let payload_len = u32::from_le_bytes(hdr[20..24].try_into().unwrap());
        assert_eq!(version, 2);
        assert_ne!(
            flags & 0x0001,
            0,
            "expected FLAG_RESPONSE in RVDT PING reply (flags={flags:#x})"
        );
        assert_eq!(opcode, 0x0002);
        assert_eq!(status, 0, "expected STATUS_OK in RVDT PING reply");
        assert_eq!(stream_id, 7);
        assert_eq!(payload_len, 16, "expected 16-byte PING reply payload");
        let mut payload = [0u8; 16];
        stream.read_exact(&mut payload).expect("read PING payload");
        let echoed_nonce = u64::from_le_bytes(payload[0..8].try_into().unwrap());
        let server_time_ms = u64::from_le_bytes(payload[8..16].try_into().unwrap());
        assert_eq!(echoed_nonce, nonce);
        assert!(server_time_ms > 0, "expected positive server_time_ms");
    }

    assert!(
        !sock_path.exists(),
        "expected bridged data Unix socket {} to be removed after local up shutdown",
        sock_path.display()
    );
}

#[test]
fn local_up_real_worker_data_relay_wires_worker_data_socket() {
    let Some(bin_dir) = real_bin_dir() else {
        return;
    };
    if !bin_dir.join("rvisor-infra-data").is_file() {
        let msg = format!(
            "rvisor-infra-data binary missing in {}; build with `cargo build --bin rvisor-infra-data`",
            bin_dir.display()
        );
        assert!(
            std::env::var_os("RVISOR_REQUIRE_REAL_WORKER").is_none(),
            "{msg}"
        );
        eprintln!("skipping: {msg}");
        return;
    }

    let tmp = TempDir::new("data-relay");
    let env_file = tmp.0.join("stack.env");
    let opts = rvisor::local::LocalUpOptions {
        mode: rvisor::local::LocalMode::Real,
        worker: rvisor::local::WorkerKind::Warden,
        bin_dir: Some(bin_dir),
        state_dir: Some(tmp.0.join("state")),
        env_file: Some(env_file.clone()),
        startup_timeout: Duration::from_secs(20),
        data_relay: true,
        ..rvisor::local::LocalUpOptions::default()
    };

    let relay_sock_path: PathBuf;
    {
        let mut stack =
            rvisor::local::LocalStack::start(&opts).expect("start local stack with --data-relay");
        assert!(
            stack.data_url().is_some(),
            "expected data_url() to be set in --data-relay mode"
        );
        assert!(
            stack.data_socket().is_none(),
            "expected data_socket() to be None in --data-relay mode, got {:?}",
            stack.data_socket()
        );
        relay_sock_path = stack
            .data_worker_socket()
            .expect("expected data_worker_socket() to be set in --data-relay mode")
            .to_path_buf();
        assert!(
            relay_sock_path.exists(),
            "expected data relay Unix socket {} to exist on disk",
            relay_sock_path.display()
        );

        let env_text = fs::read_to_string(&env_file).expect("read env file");
        assert!(
            env_text.contains(&format!("RVISOR_DATA_URL={}", stack.data_url().unwrap())),
            "RVISOR_DATA_URL missing from env file: {env_text}"
        );
        assert!(
            env_text.contains(&format!(
                "RVISOR_DATA_WORKER_SOCKET={}",
                relay_sock_path.display()
            )),
            "RVISOR_DATA_WORKER_SOCKET missing from env file: {env_text}"
        );

        // Verify the live `rvisor-worker --personality data` relay socket accepts connections.
        let probe = UnixStream::connect(&relay_sock_path)
            .expect("connect to live data_worker_socket() relay");
        drop(probe);

        let guest = stack.guest().expect("seeded real guest");
        let mut env = StackEnv::new();
        env.insert("RVISOR_API_URL".to_owned(), stack.api_url().to_owned());
        env.insert(
            "RVISOR_SPEC_DIGEST".to_owned(),
            rvisor_blob::hex_encode(&guest.spec_digest),
        );
        env.insert(
            "RVISOR_IMAGE_DIGEST".to_owned(),
            rvisor_blob::hex_encode(&guest.image_digest),
        );
        create_running_guest(&env);

        let expected_sock = relay_sock_path.to_str().expect("utf-8 socket path");
        let self_pid = std::process::id();
        let wardens = find_descendant_cmdlines(self_pid, "rvisor-warden");
        assert!(
            !wardens.is_empty(),
            "expected a live rvisor-warden descendant"
        );
        let mut matched_warden = false;
        for cmdline in &wardens {
            if flag_value(cmdline, "--data-worker-socket") == Some(expected_sock) {
                assert_eq!(
                    flag_value(cmdline, "--data-namespace"),
                    Some("tenant-1"),
                    "expected rvisor-warden to receive `--data-namespace tenant-1`, got {cmdline:?}"
                );
                assert!(
                    flag_value(cmdline, "--data-socket").is_none(),
                    "rvisor-warden must NOT receive `--data-socket` in --data-relay mode, got {cmdline:?}"
                );
                matched_warden = true;
            }
        }
        assert!(
            matched_warden,
            "expected a rvisor-warden with `--data-worker-socket {expected_sock}`, got {wardens:?}"
        );

        stack.stop();
    }

    assert!(
        !relay_sock_path.exists(),
        "expected data relay Unix socket {} to be removed after local stack shutdown",
        relay_sock_path.display()
    );
}
