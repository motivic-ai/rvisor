use std::fs;
use std::process::Command;

use super::*;

fn cmd_args(cmd: &Command) -> Vec<String> {
    cmd.get_args()
        .map(|a| a.to_str().expect("utf-8 arg").to_owned())
        .collect()
}

#[test]
fn scheduler_command_passes_data_addr_when_present_and_omits_when_absent() {
    let data_addr = SocketAddr::from(([127, 0, 0, 1], 7003));
    let with_data = build_scheduler_command(
        Path::new("/bin/rvisor-infra-scheduler"),
        Path::new("/tmp/sched-state"),
        Path::new("/tmp/sched.addr"),
        None,
        Some(data_addr),
    );
    let args = cmd_args(&with_data);
    assert!(
        args.windows(2)
            .any(|w| w == ["--data-addr", "127.0.0.1:7003"]),
        "expected --data-addr 127.0.0.1:7003 in {args:?}"
    );

    let without_data = build_scheduler_command(
        Path::new("/bin/rvisor-infra-scheduler"),
        Path::new("/tmp/sched-state"),
        Path::new("/tmp/sched.addr"),
        None,
        None,
    );
    let no_data_args = cmd_args(&without_data);
    assert!(
        !no_data_args.iter().any(|a| a == "--data-addr"),
        "unexpected --data-addr in {no_data_args:?}"
    );
}

#[test]
fn api_command_passes_data_addr_and_loopback_enroll_flags() {
    let sched_addr = SocketAddr::from(([127, 0, 0, 1], 7001));
    let data_addr = SocketAddr::from(([127, 0, 0, 1], 7003));
    let opts = LocalUpOptions {
        bind_host: IpAddr::from([0, 0, 0, 0]),
        insecure_no_auth: true,
        ..LocalUpOptions::default()
    };

    let cmd = build_api_command(
        Path::new("/bin/rvisor-infra-api"),
        sched_addr,
        Path::new("/tmp/api-state"),
        Path::new("/tmp/api.addr"),
        Path::new("/tmp/api-internal.addr"),
        Some(Path::new("/tmp/api-enroll.addr")),
        Some(data_addr),
        None,
        None,
        None,
        &opts,
    );
    let args = cmd_args(&cmd);
    assert!(
        args.windows(2)
            .any(|w| w == ["--data-addr", "127.0.0.1:7003"]),
        "expected --data-addr in {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["--enroll-listen", "127.0.0.1:0"]),
        "expected loopback --enroll-listen 127.0.0.1:0 in {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["--enroll-addr-file", "/tmp/api-enroll.addr"]),
        "expected --enroll-addr-file in {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["--enroll-scheduler-addr", "127.0.0.1:7001"]),
        "expected --enroll-scheduler-addr in {args:?}"
    );
}

#[test]
fn pager_and_worker_commands_wire_seal_key_and_pager_sockets() {
    let pager_cmd = build_pager_command(
        Path::new("/bin/rvisor-worker"),
        Path::new("/tmp/state/pager-cache"),
        Path::new("/tmp/state/blobs"),
        Path::new("/tmp/state/pager.sock"),
        Path::new("/tmp/state/pager-admin.sock"),
    );
    assert_eq!(pager_cmd.get_program(), Path::new("/bin/rvisor-worker"));
    assert_eq!(
        cmd_args(&pager_cmd),
        [
            "--personality",
            "pager",
            "--cache-dir",
            "/tmp/state/pager-cache",
            "--store-dir",
            "/tmp/state/blobs",
            "--socket",
            "/tmp/state/pager.sock",
            "--admin-socket",
            "/tmp/state/pager-admin.sock",
        ]
    );

    let opts = LocalUpOptions::default();
    let worker_cmd = build_worker_command(
        Path::new("/bin/rvisor-worker"),
        Path::new("/bin/rvisor-warden"),
        SocketAddr::from(([127, 0, 0, 1], 7001)),
        Path::new("/tmp/state/blobs"),
        Path::new("/tmp/state/worker-journal"),
        Some(Path::new("/tmp/state/peer.key")),
        Some(Path::new("/tmp/state/secrets-seal.key")),
        Some(WorkerPagerSockets {
            socket: Path::new("/tmp/state/pager.sock"),
            admin_socket: Path::new("/tmp/state/pager-admin.sock"),
        }),
        None,
        None,
        None,
        &opts,
    );
    let args = cmd_args(&worker_cmd);
    assert!(
        args.windows(2)
            .any(|w| w == ["--secrets-seal-key-file", "/tmp/state/secrets-seal.key"]),
        "expected --secrets-seal-key-file in {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["--pager-socket", "/tmp/state/pager.sock"]),
        "expected --pager-socket in {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["--pager-admin-socket", "/tmp/state/pager-admin.sock"]),
        "expected --pager-admin-socket in {args:?}"
    );
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    fs::write(path, body).expect("write fake binary");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod fake binary");
}

#[cfg(unix)]
fn install_fake_control_plane_bins(bin_dir: &Path, log_dir: &Path, with_data: bool) {
    let log_dir_str = log_dir.to_str().expect("utf-8 log dir");

    if with_data {
        let data_script = format!(
            r#"#!/usr/bin/env python3
import os, socket, sys, time
log_dir = {log_dir_str:?}
with open(os.path.join(log_dir, "order.log"), "a") as f:
    f.write("data\n")
with open(os.path.join(log_dir, "data.args"), "w") as f:
    f.write("\n".join(sys.argv[1:]) + "\n")
addr_file = None
args = sys.argv[1:]
for idx, a in enumerate(args):
    if a == "--addr-file" and idx + 1 < len(args):
        addr_file = args[idx + 1]
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.bind(("127.0.0.1", 0))
sock.listen(16)
host, port = sock.getsockname()
if addr_file:
    with open(addr_file, "w") as f:
        f.write(f"{{host}}:{{port}}\n")
print(f"listening={{host}}:{{port}}", flush=True)
while True:
    time.sleep(1)
"#
        );
        write_executable(&bin_dir.join("rvisor-infra-data"), &data_script);
    }

    let sched_script = format!(
        r#"#!/usr/bin/env python3
import os, socket, sys, time
log_dir = {log_dir_str:?}
with open(os.path.join(log_dir, "order.log"), "a") as f:
    f.write("scheduler\n")
with open(os.path.join(log_dir, "scheduler.args"), "w") as f:
    f.write("\n".join(sys.argv[1:]) + "\n")
addr_file = None
args = sys.argv[1:]
for idx, a in enumerate(args):
    if a == "--addr-file" and idx + 1 < len(args):
        addr_file = args[idx + 1]
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.bind(("127.0.0.1", 0))
sock.listen(16)
host, port = sock.getsockname()
if addr_file:
    with open(addr_file, "w") as f:
        f.write(f"{{host}}:{{port}}\n")
print(f"listening={{host}}:{{port}}", flush=True)
while True:
    time.sleep(1)
"#
    );

    let api_script = format!(
        r#"#!/usr/bin/env python3
import http.server, os, sys
log_dir = {log_dir_str:?}
with open(os.path.join(log_dir, "order.log"), "a") as f:
    f.write("api\n")
with open(os.path.join(log_dir, "api.args"), "w") as f:
    f.write("\n".join(sys.argv[1:]) + "\n")
addr_file = None
internal_addr_file = None
enroll_addr_file = None
args = sys.argv[1:]
for idx, a in enumerate(args):
    if a == "--addr-file" and idx + 1 < len(args):
        addr_file = args[idx + 1]
    elif a == "--internal-addr-file" and idx + 1 < len(args):
        internal_addr_file = args[idx + 1]
    elif a == "--enroll-addr-file" and idx + 1 < len(args):
        enroll_addr_file = args[idx + 1]
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = b'{{"status":"ok"}}\n'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, fmt, *a):
        pass
srv = http.server.HTTPServer(("127.0.0.1", 0), Handler)
host, port = srv.server_address
for path in (addr_file, internal_addr_file):
    if path:
        with open(path, "w") as f:
            f.write(f"{{host}}:{{port}}\n")
enroll_srv = http.server.HTTPServer(("127.0.0.1", 0), Handler)
ehost, eport = enroll_srv.server_address
if enroll_addr_file:
    with open(enroll_addr_file, "w") as f:
        f.write(f"{{ehost}}:{{eport}}\n")
print(f"listening={{host}}:{{port}}", flush=True)
print(f"enroll_listen={{ehost}}:{{eport}}", flush=True)
srv.serve_forever()
"#
    );

    let bench_script = "#!/usr/bin/env python3\nimport time\nwhile True:\n    time.sleep(1)\n";

    write_executable(&bin_dir.join("rvisor-infra-scheduler"), &sched_script);
    write_executable(&bin_dir.join("rvisor-infra-api"), &api_script);
    write_executable(&bin_dir.join("rvisor-bench"), bench_script);
}

#[cfg(unix)]
#[test]
fn start_real_starts_data_before_scheduler_and_api_and_wires_flags() {
    let tmp = TempDirGuard::new("rvisor-w3c-order").expect("tempdir");
    let bin_dir = tmp.path().join("bin");
    let log_dir = tmp.path().join("logs");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    fs::create_dir_all(&log_dir).expect("mkdir logs");
    install_fake_control_plane_bins(&bin_dir, &log_dir, true);

    let opts = LocalUpOptions {
        mode: LocalMode::Real,
        worker: WorkerKind::Null,
        bin_dir: Some(bin_dir),
        state_dir: Some(state_dir.clone()),
        startup_timeout: Duration::from_secs(10),
        ..LocalUpOptions::default()
    };

    let mut stack = LocalStack::start(&opts).expect("start local stack with fake binaries");

    let order: Vec<String> = fs::read_to_string(log_dir.join("order.log"))
        .expect("read order.log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        order,
        vec!["data", "scheduler", "api"],
        "rvisor-infra-data must start before scheduler and api"
    );

    let data_addr = stack.data_addr().expect("data_addr populated");
    let data_addr_str = data_addr.to_string();
    let sched_args: Vec<String> = fs::read_to_string(log_dir.join("scheduler.args"))
        .expect("read scheduler.args")
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        sched_args
            .windows(2)
            .any(|w| w == ["--data-addr", data_addr_str.as_str()]),
        "expected scheduler to receive --data-addr {data_addr_str}, got {sched_args:?}"
    );

    let api_args: Vec<String> = fs::read_to_string(log_dir.join("api.args"))
        .expect("read api.args")
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        api_args
            .windows(2)
            .any(|w| w == ["--data-addr", data_addr_str.as_str()]),
        "expected api to receive --data-addr {data_addr_str}, got {api_args:?}"
    );
    assert!(
        api_args
            .windows(2)
            .any(|w| w == ["--enroll-listen", "127.0.0.1:0"]),
        "expected api to receive --enroll-listen 127.0.0.1:0, got {api_args:?}"
    );
    let expected_enroll_file = state_dir.join("api-enroll.addr").display().to_string();
    assert!(
        api_args
            .windows(2)
            .any(|w| w == ["--enroll-addr-file", expected_enroll_file.as_str()]),
        "expected api to receive --enroll-addr-file {expected_enroll_file}, got {api_args:?}"
    );
    assert!(
        api_args.iter().any(|a| a == "--enroll-scheduler-addr"),
        "expected api to receive --enroll-scheduler-addr, got {api_args:?}"
    );

    let enroll_url = stack.enroll_url().expect("enroll_url populated");
    assert!(
        enroll_url.starts_with("http://127.0.0.1:"),
        "unexpected enroll_url: {enroll_url}"
    );
    assert_ne!(
        stack.enroll_addr(),
        Some(stack.api_addr()),
        "enroll_addr must not alias the public api_addr"
    );

    let env_text = format_env_file(&stack, None);
    assert!(
        env_text.contains(&format!("RVISOR_DATA_URL={data_addr_str}\n")),
        "missing RVISOR_DATA_URL in {env_text}"
    );
    assert!(
        env_text.contains(&format!("RVISOR_ENROLL_URL={enroll_url}\n")),
        "missing RVISOR_ENROLL_URL in {env_text}"
    );

    // Reverse-order shutdown tears down workers -> api -> scheduler -> data.
    let child_labels: Vec<&str> = stack.children.iter().map(ChildGuard::label).collect();
    assert_eq!(
        child_labels,
        vec![
            "rvisor-bench null-worker",
            "rvisor-infra-api",
            "rvisor-infra-scheduler",
            "rvisor-infra-data",
        ],
        "unexpected shutdown order"
    );

    stack.stop();
}

#[cfg(unix)]
#[test]
fn start_real_gracefully_falls_back_when_data_binary_missing() {
    let tmp = TempDirGuard::new("rvisor-w3c-nodata").expect("tempdir");
    let bin_dir = tmp.path().join("bin");
    let log_dir = tmp.path().join("logs");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    fs::create_dir_all(&log_dir).expect("mkdir logs");
    install_fake_control_plane_bins(&bin_dir, &log_dir, false);

    let opts = LocalUpOptions {
        mode: LocalMode::Real,
        worker: WorkerKind::Null,
        bin_dir: Some(bin_dir),
        state_dir: Some(state_dir),
        startup_timeout: Duration::from_secs(10),
        ..LocalUpOptions::default()
    };

    let mut stack = LocalStack::start(&opts).expect("start local stack without rvisor-infra-data");
    assert!(stack.data_addr().is_none());
    assert!(stack.enroll_url().is_some());

    let sched_args = fs::read_to_string(log_dir.join("scheduler.args")).expect("scheduler.args");
    assert!(!sched_args.contains("--data-addr"));
    let api_args = fs::read_to_string(log_dir.join("api.args")).expect("api.args");
    assert!(!api_args.contains("--data-addr"));

    stack.stop();
}
