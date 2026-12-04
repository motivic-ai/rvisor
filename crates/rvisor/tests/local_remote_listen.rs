#![forbid(unsafe_code)]

//! `rvisor local up --listen <ip> --api-key-file <path>`: the API faces `<ip>` behind a key read
//! from a file, everything else stays on loopback, and a non-loopback address without a key is
//! refused. A missing key file is written with a fresh key; `--client-env` is the only other file
//! that holds it. `127.0.0.2` stands in for a second NIC.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const KEY: &str = "rvk_test_remote_listen_key";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-remote-listen-{label}-{}-{n}",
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

/// Close stdin (`--exit-on-stdin-eof`), then SIGTERM the exact PID so `rvisor`'s Drop kills its
/// children's process groups; SIGKILL only after a bounded wait.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("child")
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(st) = self.child().try_wait().expect("try_wait") {
                self.0 = None;
                return Some(st);
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let Some(child) = self.0.as_mut() else {
            return;
        };
        drop(child.stdin.take());
        let pid = child.id();
        if self.wait_exit(Duration::from_secs(5)).is_some() {
            return;
        }
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stderr(Stdio::null())
            .status();
        if self.wait_exit(Duration::from_secs(10)).is_none()
            && let Some(mut child) = self.0.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn local_up(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor"));
    cmd.env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_API_KEY_FILE")
        .args(["local", "up"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn expect_refusal(args: &[&str], needle: &str) {
    let mut child = local_up(args).spawn().expect("spawn rvisor local up");
    let mut stderr = child.stderr.take().expect("stderr");
    let mut guard = ChildGuard(Some(child));
    let status = guard
        .wait_exit(Duration::from_secs(10))
        .unwrap_or_else(|| panic!("`local up {args:?}` started instead of refusing"));
    let mut text = String::new();
    stderr.read_to_string(&mut text).expect("read stderr");
    assert!(!status.success(), "{args:?}: {text}");
    assert!(text.contains(needle), "{args:?}: {text}");
}

#[test]
fn non_loopback_listen_without_a_key_is_refused() {
    let tmp = TempDir::new("refuse");
    let key_file = tmp.0.join("api.key");
    fs::write(&key_file, format!("{KEY}\n")).unwrap();
    let key_file = key_file.to_str().unwrap();
    for listen in ["0.0.0.0", "192.0.2.1:0", "[2001:db8::1]:0"] {
        expect_refusal(
            &["--mode", "sim", "--listen", listen],
            "beyond loopback without a key",
        );
    }
    expect_refusal(
        &[
            "--listen",
            "127.0.0.1",
            "--api-key",
            "k",
            "--api-key-file",
            key_file,
        ],
        "only one of",
    );
    let empty = tmp.0.join("empty.key");
    fs::write(&empty, "\n").unwrap();
    expect_refusal(
        &["--api-key-file", empty.to_str().unwrap()],
        "one key without whitespace",
    );
}

fn http_status(addr: SocketAddr, bearer: Option<&str>) -> u16 {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let auth = bearer
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "GET /v1/sandboxes HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    line.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("bad status line `{line}`"))
}

fn control_plane_bins() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_BIN_EXE_rvisor"))
        .parent()?
        .to_path_buf();
    let ok = ["rvisor-infra-scheduler", "rvisor-infra-api", "rvisor-bench"]
        .iter()
        .all(|b| dir.join(b).is_file());
    if !ok {
        eprintln!(
            "skipping: build `--bin rvisor-infra-scheduler --bin rvisor-infra-api --bin rvisor-bench` first"
        );
    }
    ok.then_some(dir)
}

#[cfg(target_os = "linux")]
#[test]
fn listen_with_key_file_serves_that_address_behind_the_key() {
    let Some(bin_dir) = control_plane_bins() else {
        return;
    };
    let tmp = TempDir::new("serve");
    let key_file = tmp.0.join("api.key");
    let stderr_file = tmp.0.join("stderr.log");
    let env_file = tmp.0.join("stack.env");
    let client_env = tmp.0.join("client.env");
    let state_dir = tmp.0.join("state");
    let mut child = local_up(&[
        "--mode",
        "real",
        "--worker",
        "null",
        "--listen",
        "127.0.0.2",
    ])
    .arg("--api-key-file")
    .arg(&key_file)
    .arg("--bin-dir")
    .arg(&bin_dir)
    .arg("--state-dir")
    .arg(&state_dir)
    .arg("--env-file")
    .arg(&env_file)
    .arg("--client-env")
    .arg(&client_env)
    .args(["--startup-timeout", "15000ms", "--exit-on-stdin-eof"])
    .stderr(fs::File::create(&stderr_file).unwrap())
    .spawn()
    .expect("spawn rvisor local up");
    let stdout = child.stdout.take().expect("stdout");
    let mut guard = ChildGuard(Some(child));
    let rvisor_pid = guard.child().id();

    let mut banner = String::new();
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("read banner");
        let done = line.starts_with("RVISOR_API_KEY_FILE=");
        banner.push_str(&line);
        banner.push('\n');
        if done {
            break;
        }
    }
    let env_text = fs::read_to_string(&env_file).expect("env file");
    let key_path = fs::canonicalize(&key_file).expect("local up wrote the missing key file");
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&key_path).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600, "key file mode {mode:o}");
    let key = fs::read_to_string(&key_path).unwrap();
    let key = key.trim();
    assert!(key.len() >= 32, "generated key is {} chars", key.len());
    for text in [&banner, &env_text] {
        assert!(
            text.contains(&format!("RVISOR_API_KEY_FILE={}\n", key_path.display())),
            "{text}"
        );
        assert!(!text.contains(key), "key leaked: {text}");
    }
    let url = env_text
        .lines()
        .find_map(|l| l.strip_prefix("RVISOR_API_URL="))
        .expect("RVISOR_API_URL in env file");
    let addr: SocketAddr = url.strip_prefix("http://").unwrap().parse().unwrap();
    assert_eq!(addr.ip().to_string(), "127.0.0.2", "{url}");
    let rpc_url = env_text
        .lines()
        .find_map(|l| l.strip_prefix("RVISOR_RPC_URL="))
        .expect("RVISOR_RPC_URL in env file");
    let rpc_addr: SocketAddr = rpc_url.strip_prefix("rvrp://").unwrap().parse().unwrap();
    assert_eq!(rpc_addr.ip().to_string(), "127.0.0.2", "{rpc_url}");
    let client_mode =
        std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&client_env).unwrap().permissions());
    assert_eq!(
        client_mode & 0o777,
        0o600,
        "client env mode {client_mode:o}"
    );
    assert_eq!(
        fs::read_to_string(&client_env).unwrap(),
        format!("RVISOR_API_URL={url}\nRVISOR_RPC_URL={rpc_url}\nRVISOR_API_KEY={key}\n")
    );
    let sched = fs::read_to_string(state_dir.join("sched.addr")).unwrap();
    assert!(
        sched.trim().starts_with("127.0.0.1:"),
        "scheduler at {sched}"
    );

    for pid in descendants(rvisor_pid) {
        let argv = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&argv);
        assert!(!cmdline.contains(key), "key in argv of pid {pid}");
        assert!(
            !cmdline.contains("--lease-duration-ms"),
            "unexpected --lease-duration-ms stand-in in argv of pid {pid}: {cmdline}"
        );
    }

    assert_eq!(http_status(addr, None), 401);
    assert_eq!(http_status(addr, Some("wrong-key")), 401);
    assert_eq!(http_status(addr, Some(key)), 200);

    let created = Command::new(env!("CARGO_BIN_EXE_rvisor"))
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_RPC_URL")
        .env("RVISOR_API_URL", url)
        .env("RVISOR_API_KEY_FILE", &key_path)
        .args(["--json", "sandbox", "create"])
        .output()
        .expect("run rvisor create");
    assert!(
        created.status.success(),
        "create with RVISOR_API_KEY_FILE failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let denied = Command::new(env!("CARGO_BIN_EXE_rvisor"))
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_API_KEY_FILE")
        .env_remove("RVISOR_RPC_URL")
        .env("RVISOR_API_URL", url)
        .args(["--json", "sandbox", "create"])
        .output()
        .expect("run rvisor create");
    assert!(!denied.status.success(), "create without a key succeeded");

    // RVRP endpoint on the same non-127.0.0.1 bind address enforces the same API key.
    let rpc_denied_no_key = Command::new(env!("CARGO_BIN_EXE_rvisor"))
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_API_KEY_FILE")
        .env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_RPC_URL")
        .args(["--url", rpc_url, "--json", "sandbox", "ls"])
        .output()
        .expect("run rvisor ls over RVRP without key");
    assert!(
        !rpc_denied_no_key.status.success(),
        "RVRP ls without a key succeeded: {}",
        String::from_utf8_lossy(&rpc_denied_no_key.stdout)
    );
    let rpc_denied_wrong_key = Command::new(env!("CARGO_BIN_EXE_rvisor"))
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_API_KEY_FILE")
        .env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_RPC_URL")
        .args([
            "--url",
            rpc_url,
            "--api-key",
            "wrong-key",
            "--json",
            "sandbox",
            "ls",
        ])
        .output()
        .expect("run rvisor ls over RVRP with wrong key");
    assert!(
        !rpc_denied_wrong_key.status.success(),
        "RVRP ls with wrong key succeeded: {}",
        String::from_utf8_lossy(&rpc_denied_wrong_key.stdout)
    );
    let rpc_allowed = Command::new(env!("CARGO_BIN_EXE_rvisor"))
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_API_KEY_FILE")
        .env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_RPC_URL")
        .args([
            "--url",
            rpc_url,
            "--api-key",
            key,
            "--json",
            "sandbox",
            "ls",
        ])
        .output()
        .expect("run rvisor ls over RVRP with valid key");
    assert!(
        rpc_allowed.status.success(),
        "RVRP ls with valid key failed: {}",
        String::from_utf8_lossy(&rpc_allowed.stderr)
    );

    drop(guard.child().stdin.take());
    let exit = guard
        .wait_exit(Duration::from_secs(10))
        .expect("local up ignored stdin EOF");
    assert!(exit.success(), "rvisor local up exited with {exit}");

    let mut written = vec![stderr_file];
    let mut dirs = vec![state_dir];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push(entry.path()),
                _ => written.push(entry.path()),
            }
        }
    }
    for path in written {
        let bytes = fs::read(&path).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(key),
            "key in {}",
            path.display()
        );
    }
}

#[cfg(target_os = "linux")]
fn descendants(root: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut queue = vec![root];
    while let Some(pid) = queue.pop() {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let text = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            for child in text.split_whitespace().filter_map(|t| t.parse().ok()) {
                out.push(child);
                queue.push(child);
            }
        }
    }
    out
}
