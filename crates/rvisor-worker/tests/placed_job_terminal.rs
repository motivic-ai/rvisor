#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! A placed job always reaches a terminal record: the real `rvisor-infra-scheduler`,
//! `rvisor-infra-api` and `rvisor-worker` binaries, with this test binary standing in for a
//! warden that fails its start the way `rvisor-warden` does for a spec it cannot load.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore, hash_index};
use rvisor_infra_api::format_blob_id_hex;
use rvisor_warden_control::{ControlCommand, WardenControlServer};

const APP_IMAGE_ALIAS: &str = "app";
const APP_COMMAND_JSON: &str = r#""image":"app","command":["/bin/true"]"#;

fn new_temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-placed-terminal-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(cmd: &mut Command) -> ChildGuard {
    ChildGuard(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn stack process"),
    )
}

/// `<target>/<profile>` with the scheduler and API binaries built from this checkout.
fn profile_dir() -> PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let worker = PathBuf::from(env!("CARGO_BIN_EXE_rvisor-worker"));
            let dir = worker.parent().expect("profile dir").to_path_buf();
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let mut cmd = Command::new(env!("CARGO"));
            cmd.current_dir(root).args([
                "build",
                "-p",
                "rvisor-infra-scheduler",
                "-p",
                "rvisor-infra-api",
            ]);
            if dir.file_name().is_some_and(|n| n == "release") {
                cmd.arg("--release");
            }
            let status = cmd.status().expect("run cargo build");
            assert!(
                status.success(),
                "building scheduler and API failed: {status}"
            );
            dir
        })
        .clone()
}

#[test]
fn placed_job_terminal_warden_mode() {
    let Ok(sock) = std::env::var("RVISOR_PJT_WARDEN_SOCK") else {
        return;
    };
    let silent = std::env::var("RVISOR_PJT_WARDEN_MODE").is_ok_and(|m| m == "silent");
    let parent = std::os::unix::process::parent_id();
    let server = WardenControlServer::bind(&sock).expect("bind stand-in warden");
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && std::os::unix::process::parent_id() == parent {
        match server.recv_command_timeout(Duration::from_millis(50)) {
            Ok(Some(ControlCommand::StartColdBoot(_))) if silent => {
                if let Ok(marker) = std::env::var("RVISOR_PJT_STARTED") {
                    let _ = fs::write(marker, b"");
                }
            }
            Ok(Some(ControlCommand::StartColdBoot(start))) => {
                let _ = server.notify_start_failed(
                    -10,
                    format!(
                        "blob error: blob not found: i/{}",
                        hex(&start.spec_blob.digest)
                    ),
                );
            }
            Ok(Some(ControlCommand::Terminate(_))) | Err(_) => return,
            _ => {}
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn write_warden_launcher(dir: &Path, mode: &str) -> PathBuf {
    let path = dir.join("warden.sh");
    let script = format!(
        "#!/bin/sh\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         RVISOR_PJT_WARDEN_SOCK=\"$SOCK\" RVISOR_PJT_WARDEN_MODE={mode} RVISOR_PJT_STARTED=\"{}\" exec \"{}\" --exact placed_job_terminal_warden_mode --nocapture\n",
        dir.join("started").display(),
        std::env::current_exe().expect("current_exe").display()
    );
    fs::write(&path, script).expect("write launcher");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod launcher");
    path
}

fn wait_for_addr(path: &Path) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(addr) = fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            return addr;
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

struct Stack {
    worker: ChildGuard,
    _api: ChildGuard,
    _scheduler: ChildGuard,
    api: SocketAddr,
    app_spec_hex: String,
    tmp: tempfile::TempDir,
}

/// The scheduler runs with a 10 min lease by default: it does not answer `LeaseRenewRequest`
/// yet (#393).
fn start_stack(label: &str) -> Stack {
    start_stack_with(label, "fail", &["--lease-duration-ms", "600000"])
}

fn start_stack_with(label: &str, warden_mode: &str, scheduler_args: &[&str]) -> Stack {
    let bins = profile_dir();
    let tmp = new_temp_dir(label);
    let path = |p: &str| tmp.path().join(p);
    for d in ["sched", "api", "api-blobs", "blobs", "journal"] {
        fs::create_dir_all(path(d)).unwrap();
    }
    // Seed a separate API blob dir with a dummy image alias so `POST /v1/sandboxes` composes
    // a deterministic `ColdBootSpec` whose digest is absent from (or corrupted in) the worker's
    // own `--blob-dir`.
    let api_store = LocalDirStore::open(path("api-blobs")).expect("open api blob store");
    let image = hash_index(b"placed-job-terminal-dummy-image");
    api_store
        .put(&image, b"placed-job-terminal-dummy-image")
        .expect("put dummy image blob");
    let spec_bytes = ColdBootSpec {
        image,
        argv: vec!["/bin/true".to_owned()],
        env: Vec::new(),
        tty: false,
        options: ColdBootOptions::default(),
    }
    .encode()
    .expect("encode ColdBootSpec");
    let app_spec_hex = hex(&hash_index(&spec_bytes).digest);
    let image_alias_arg = format!("{APP_IMAGE_ALIAS}={}", format_blob_id_hex(&image));

    let scheduler = spawn(
        Command::new(bins.join("rvisor-infra-scheduler"))
            .args(["--listen", "127.0.0.1:0"])
            .args(scheduler_args)
            .arg("--state-dir")
            .arg(path("sched"))
            .arg("--addr-file")
            .arg(path("sched.addr")),
    );
    let sched_addr = wait_for_addr(&path("sched.addr"));
    let api = spawn(
        Command::new(bins.join("rvisor-infra-api"))
            .args(["--listen", "127.0.0.1:0"])
            .arg("--scheduler")
            .arg(sched_addr.to_string())
            .arg("--state-dir")
            .arg(path("api"))
            .arg("--addr-file")
            .arg(path("api.addr"))
            .arg("--blob-dir")
            .arg(path("api-blobs"))
            .arg("--image-alias")
            .arg(&image_alias_arg),
    );
    let api_addr = wait_for_addr(&path("api.addr"));
    let worker = spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(sched_addr.to_string())
            .args(["--listen", "127.0.0.1:0"])
            .arg("--blob-dir")
            .arg(path("blobs"))
            .arg("--journal-dir")
            .arg(path("journal"))
            .arg("--warden-bin")
            .arg(write_warden_launcher(tmp.path(), warden_mode)),
    );
    Stack {
        worker,
        _api: api,
        _scheduler: scheduler,
        api: api_addr,
        app_spec_hex,
        tmp,
    }
}

fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect API");
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Accept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).expect("read API response");
    let status = out
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("malformed response: {out}"));
    let body = out.split_once("\r\n\r\n").map_or("", |(_, b)| b).to_owned();
    (status, body)
}

/// Create, retrying while the worker is still joining (`503`).
fn create(stack: &Stack, body: &str) -> (u16, String) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, resp) = http(stack.api, "POST", "/v1/sandboxes", body);
        if status != 503 || Instant::now() >= deadline {
            return (status, resp);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn job_id(body: &str) -> String {
    let rest = body
        .split_once(r#""id":""#)
        .or_else(|| body.split_once(r#""job_id":""#))
        .unwrap_or_else(|| panic!("no id/job_id in {body}"))
        .1;
    rest[..rest.find('"').unwrap()].to_owned()
}

/// Poll until the job is `exited`; returns its body.
fn wait_exited(stack: &Stack, id: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, body) = http(stack.api, "GET", &format!("/v1/sandboxes/{id}"), "");
        assert_eq!(status, 200, "{body}");
        if body.contains(r#""state":"exited""#) {
            return body;
        }
        assert!(
            Instant::now() < deadline,
            "job {id} never reached an exit record: {body}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn terminate(stack: &Stack, id: &str) -> (u16, String) {
    http(
        stack.api,
        "POST",
        &format!("/v1/sandboxes/{id}/terminate"),
        r#"{"grace_ms":0}"#,
    )
}

fn assert_failed_exit_once(body: &str) {
    assert!(body.contains(r#""reason":"failed""#), "{body}");
    assert!(body.contains(r#""exit_count":1"#), "{body}");
}

fn assert_spawn_failed_ends_in_exit(with_app_spec: bool, message_needle: Option<&str>) {
    let stack = start_stack("wait");
    let spec_field = if with_app_spec {
        format!(",{APP_COMMAND_JSON}")
    } else {
        String::new()
    };
    let (status, body) = create(
        &stack,
        &format!(r#"{{"wait":true,"wait_timeout_ms":30000{spec_field}}}"#),
    );
    assert_eq!(status, 502, "{body}");
    assert!(body.contains(r#""error":"spawn_failed""#), "{body}");
    let needle = message_needle.unwrap_or(stack.app_spec_hex.as_str());
    assert!(body.contains(needle), "{body}");
    let id = job_id(&body);
    assert_failed_exit_once(&wait_exited(&stack, &id));
    let (status, body) = terminate(&stack, &id);
    assert_eq!(status, 200, "terminate of a failed spawn: {body}");
    assert!(body.contains(r#""status":"already_exited""#), "{body}");
    assert_failed_exit_once(&wait_exited(&stack, &id));
}

#[test]
fn create_without_spec_digest_fails_the_spawn_and_ends_in_an_exit_record() {
    assert_spawn_failed_ends_in_exit(false, Some("spec_digest"));
}

#[test]
fn create_with_unknown_spec_digest_fails_the_spawn_and_ends_in_an_exit_record() {
    assert_spawn_failed_ends_in_exit(true, None);
}

#[test]
fn terminate_right_after_a_failing_create_ends_in_one_exit_record() {
    let stack = start_stack("nowait");
    for req_body in ["{}".to_owned(), format!("{{{APP_COMMAND_JSON}}}")] {
        let (status, body) = create(&stack, &req_body);
        assert!(status == 200 || status == 201, "{body}");
        let id = job_id(&body);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, body) = terminate(&stack, &id);
            if status == 200 {
                break;
            }
            assert!(
                status == 409 && body.contains("job_not_placed") && Instant::now() < deadline,
                "terminate of {id}: {status} {body}"
            );
            thread::sleep(Duration::from_millis(20));
        }
        // A terminate that beats `SpawnBatch` to the worker records a pre-spawn
        // terminate tombstone (#522), so the worker refuses the late spawn with
        // `RefusalReason::Tombstoned` and the scheduler commits `ExitReason::Killed`.
        // If `SpawnBatch` arrives first, startup fails with `ExitReason::Failed`.
        let exited = wait_exited(&stack, &id);
        assert!(
            exited.contains(r#""reason":"failed""#) || exited.contains(r#""reason":"killed""#),
            "{exited}"
        );
        assert!(exited.contains(r#""exit_count":1"#), "{exited}");
    }
}

#[test]
fn a_spawn_refused_for_an_unusable_spec_ends_in_an_exit_record() {
    let stack = start_stack("refused");
    let blobs = stack.tmp.path().join("blobs").join("i");
    fs::create_dir_all(&blobs).unwrap();
    fs::write(blobs.join(&stack.app_spec_hex), b"junk").unwrap();
    let (status, body) = create(
        &stack,
        &format!(r#"{{"wait":true,"wait_timeout_ms":30000,{APP_COMMAND_JSON}}}"#),
    );
    assert_eq!(status, 502, "{body}");
    assert!(body.contains("refused the spawn: InvalidSpec"), "{body}");
    assert_failed_exit_once(&wait_exited(&stack, &job_id(&body)));
}

#[test]
fn a_spawn_on_a_worker_that_departs_ends_in_an_exit_record() {
    let mut stack = start_stack_with(
        "departed",
        "silent",
        &["--lease-duration-ms", "3000", "--fence-margin-ms", "1000"],
    );
    let (status, body) = create(&stack, &format!("{{{APP_COMMAND_JSON}}}"));
    assert!(status == 200 || status == 201, "{body}");
    let id = job_id(&body);
    assert!(
        wait_for_file(&stack.tmp.path().join("started"), Duration::from_secs(60)),
        "the silent warden never received its start"
    );
    let _ = stack.worker.0.kill();
    let _ = stack.worker.0.wait();
    assert_failed_exit_once(&wait_exited(&stack, &id));
}

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}
