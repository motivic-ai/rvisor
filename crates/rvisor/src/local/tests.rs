use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use rvisor_blob::{BlobStore, LocalDirStore, hex_encode};

use super::fixtures::{
    VIVID_KERNEL_NAME, client_api_url, client_rpc_url, write_ephemeral_key_file,
};
use super::process::{DRAIN_CHUNK_BYTES, MAX_UNIX_SOCKET_PATH_BYTES, TAIL_MAX_BYTES, drain_pipe};
use super::spawn::{add_worker_edge, check_edge_capability, try_start_data_service};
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
            Some(key),
            None,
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
        None,
        None,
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
        None,
        None,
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
    let started = try_start_data_service(&opts, &state_dir, None).expect("try_start_data_service");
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
        Path::new("/tmp/api-internal.addr"),
        None,
        None,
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
        Path::new("/tmp/api-internal.addr"),
        None,
        None,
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
        Path::new("/tmp/api-internal.addr"),
        None,
        None,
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

#[test]
fn issue_edge_token_rejects_unsafe_service_segment() {
    let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    for bad in [
        "",
        "../admin",
        "svc/evil",
        r"svc\evil",
        "svc\r\nX-Injected: 1",
        "svc?x=1",
    ] {
        let err = issue_edge_token(addr, "rvk_admin", bad, 1, None, deadline)
            .expect_err(&format!("expected rejection of service `{bad:?}`"));
        assert!(
            err.contains("invalid edge service name"),
            "unexpected error for `{bad:?}`: {err}"
        );
    }
}
