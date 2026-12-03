#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rvisor::local::{DEFAULT_GUEST, TempDirGuard};
use rvisor_sdk::{Client, ClientConfig, CreateSandboxRequest, JobId, WaitOptions};

const TEST: &str = "local_edge_routes_to_sandbox";
const WAIT: Duration = Duration::from_secs(15);

struct Stack(Child);

impl Stack {
    fn stop(&mut self) {
        drop(self.0.stdin.take());
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "local up exited {status}");
                return;
            }
            assert!(Instant::now() < deadline, "local up did not stop on EOF");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        use rustix::process::{Pid, Signal, kill_process};

        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = kill_process(Pid::from_child(&self.0), Signal::TERM);
        }
        drop(self.0.stdin.take());
        let deadline = Instant::now() + WAIT;
        while matches!(self.0.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

struct Guest<'a>(&'a Client, Option<JobId>);

impl Guest<'_> {
    fn stop(&mut self) -> rvisor_sdk::Result<()> {
        let Some(job) = self.1 else {
            return Ok(());
        };
        self.0.terminate_sandbox(job, Some(0))?;
        self.0.wait_for_exit(
            job,
            WaitOptions {
                timeout: Some(WAIT),
                ..Default::default()
            },
        )?;
        self.1 = None;
        Ok(())
    }
}

impl Drop for Guest<'_> {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn unavailable(what: &str) {
    assert!(
        std::env::var("RVISOR_REQUIRE_LOCAL_EDGE").as_deref() != Ok("1"),
        "{TEST}: {what} unavailable"
    );
    eprintln!("SKIP {TEST}: {what} unavailable");
}

fn http(addr: SocketAddr, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, WAIT).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    let (headers, body) = reply.split_once("\r\n\r\n").unwrap();
    (
        headers.split_whitespace().nth(1).unwrap().parse().unwrap(),
        body.into(),
    )
}

#[test]
fn local_edge_routes_to_sandbox() {
    let cli = Path::new(env!("CARGO_BIN_EXE_rvisor"));
    let bin = cli.parent().unwrap();
    if std::env::var_os("RVISOR_TEST_INSIDE_LOCAL_EDGE_NETNS").is_none() {
        for name in [
            "rvisor-infra-scheduler",
            "rvisor-infra-api",
            "rvisor-worker",
            "rvisor-warden",
            "rvisor-infra-edge",
        ] {
            if !bin.join(name).is_file() {
                return unavailable(name);
            }
        }
        if !Command::new("unshare")
            .args(["-Urn", "--", "true"])
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return unavailable("unshare -Urn");
        }
        if !Path::new("/dev/net/tun").exists() {
            return unavailable("/dev/net/tun");
        }
        let result = Command::new("unshare")
            .args(["-Urn", "--"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("RVISOR_TEST_INSIDE_LOCAL_EDGE_NETNS", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        let out = String::from_utf8(result.stdout).unwrap();
        println!(
            "{}",
            out.lines()
                .find(|s| s.starts_with(&format!("RAN {TEST}:")))
                .expect("missing RAN line")
        );
        return;
    }
    assert!(
        Command::new("ip")
            .args(["link", "set", "lo", "up"])
            .status()
            .unwrap()
            .success()
    );
    let temp = TempDirGuard::new("le").unwrap();
    let dir = temp.path();
    let fixtures = dir.join("fixtures");
    fs::create_dir(&fixtures).unwrap();
    let guest = fixtures.join(DEFAULT_GUEST);
    let target = format!("{}-unknown-linux-musl", std::env::consts::ARCH);
    assert!(
        Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                &target,
                "-C",
                "linker=rust-lld",
                "-C",
                "relocation-model=static",
                "-O",
                "-o"
            ])
            .arg(&guest)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guests/local_edge_http.rs"))
            .status()
            .unwrap()
            .success()
    );
    for name in ["api.addr", "sched.addr"] {
        fs::write(dir.join(name), "127.0.0.1:0\n").unwrap();
    }
    let env_file = dir.join("stack.env");
    let mut stack = Stack(
        Command::new(cli)
            .args([
                "local",
                "up",
                "--worker",
                "real",
                "--edge",
                "--edge-service-id",
                "web",
                "--exit-on-stdin-eof",
                "--bin-dir",
            ])
            .arg(bin)
            .arg("--fixtures-dir")
            .arg(&fixtures)
            .arg("--state-dir")
            .arg(dir)
            .arg("--env-file")
            .arg(&env_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(fs::File::create(dir.join("out")).unwrap()))
            .stderr(Stdio::from(fs::File::create(dir.join("err")).unwrap()))
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + WAIT;
    while !env_file.is_file() {
        assert!(
            stack.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "startup: {}",
            fs::read_to_string(dir.join("err")).unwrap()
        );
        thread::sleep(Duration::from_millis(10));
    }
    let env = fs::read_to_string(&env_file).unwrap();
    let env: BTreeMap<_, _> = env.lines().filter_map(|s| s.split_once('=')).collect();
    let key = fs::read_to_string(env["RVISOR_API_KEY_FILE"]).unwrap();
    let api = env["RVISOR_API_URL"];
    let client = Client::new(ClientConfig::new(api).with_api_key(key.trim())).unwrap();
    assert_eq!(client.list_workers().unwrap().len(), 1);

    let status = Command::new(cli)
        .args(["local", "status", "--state-dir"])
        .arg(dir)
        .output()
        .unwrap();
    assert!(status.status.success());
    let status = String::from_utf8(status.stdout).unwrap();
    let pids: Vec<_> = status
        .lines()
        .filter_map(|l| l.split_once(" pid="))
        .map(|(label, p)| {
            (
                label,
                PathBuf::from(format!("/proc/{}", p.parse::<u32>().unwrap())),
            )
        })
        .collect();
    for required in [
        "rvisor-infra-api",
        "rvisor-worker",
        "rvisor-infra-scheduler",
        "rvisor-infra-edge",
    ] {
        assert!(
            pids.iter()
                .any(|(label, p)| *label == required && p.is_dir())
        );
    }
    let summary = status
        .lines()
        .find(|l| l.starts_with("edge listen="))
        .unwrap();
    assert!(summary.contains(" service_id=web "));
    let field = |prefix| {
        summary
            .split_whitespace()
            .find_map(|s| s.strip_prefix(prefix))
            .unwrap()
    };
    let listen = field("listen=").parse().unwrap();
    let device = format!("{}:", field("tun="));
    let device_exists = || {
        let links = Command::new("ip")
            .args(["-o", "link", "show"])
            .output()
            .unwrap();
        assert!(links.status.success());
        String::from_utf8(links.stdout)
            .unwrap()
            .split_whitespace()
            .any(|s| s == device)
    };
    assert!(device_exists());
    assert!(
        fs::read_to_string(dir.join("rvisor-infra-edge.out"))
            .unwrap()
            .contains("service-router ready ")
    );
    assert!(!dir.join("edge.token").exists());

    let job = client
        .create_sandbox(
            &CreateSandboxRequest::new()
                .with_spec_digest(rvisor_sdk::parse_digest(env["RVISOR_SPEC_DIGEST"]).unwrap())
                .with_image_digest(rvisor_sdk::parse_digest(env["RVISOR_IMAGE_DIGEST"]).unwrap())
                .with_wait_ready(true),
        )
        .unwrap()
        .job_id;
    let mut guest_guard = Guest(&client, Some(job));
    let deadline = Instant::now() + WAIT;
    let port: u16 = loop {
        let out = client.sandbox_output(job, 0).unwrap();
        let output = String::from_utf8_lossy(&out.data);
        if let Some(port) = output
            .split_inclusive('\n')
            .filter(|l| l.ends_with('\n'))
            .find_map(|l| l.trim().strip_prefix("port=")?.parse().ok())
        {
            break port;
        }
        assert!(
            Instant::now() < deadline,
            "guest did not report a port: {output}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_ne!(port, 0);
    let worker = &pids
        .iter()
        .find(|(name, _)| *name == "rvisor-worker")
        .unwrap()
        .1;
    let wardens: Vec<_> = fs::read_dir(worker.join("task"))
        .unwrap()
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|line| {
            line.split_whitespace()
                .map(|pid| Path::new("/proc").join(pid))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(!wardens.is_empty(), "worker has no sandbox process");

    let ip = Ipv6Addr::from(
        (0xfd00_7276_u128 << 96) | (u128::from(job.shard) << 64) | u128::from(job.sequence),
    );
    let host = "web.apps.rvisor.local";
    let body = format!(
        r#"{{"hostname":"{host}","tenant_id":1,"target":{{"kind":"replica_pool","service_id":"web","auth_mode":"public","replicas":[{{"job_id":"{job}","endpoint":"[{ip}]:{port}"}}]}}}}"#
    );
    let api = api.strip_prefix("http://").unwrap().parse().unwrap();
    let (code, detail) = http(
        api,
        &format!(
            "POST /v1/ingress/routes HTTP/1.1\r\nHost: {api}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            key.trim(),
            body.len()
        ),
    );
    assert_eq!(code, 201, "{detail}");

    let deadline = Instant::now() + WAIT;
    let path = format!("/probe/{job}");
    loop {
        let (code, answer) = http(
            listen,
            &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
        );
        if code == 200 {
            assert_eq!(answer, format!("sandbox received GET {path} HTTP/1.1"));
            break;
        }
        assert!(Instant::now() < deadline, "edge HTTP {code}: {answer}");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        fs::read_to_string(dir.join("err"))
            .unwrap()
            .contains(summary)
    );
    guest_guard.stop().unwrap();
    stack.stop();
    for (label, pid) in pids {
        assert!(!pid.exists(), "{label} still has a process entry");
    }
    assert!(
        wardens.iter().all(|pid| !pid.exists()),
        "worker child still has a process entry"
    );
    for log in [
        "out",
        "err",
        "rvisor-infra-edge.out",
        "rvisor-infra-edge.err",
    ] {
        assert!(
            !fs::read_to_string(dir.join(log)).unwrap().contains("rvrt_"),
            "router token in {log}"
        );
    }
    assert!(!device_exists());
    assert!(!dir.join("local.status").exists());
    println!(
        "RAN {TEST}: HTTP 200 from sandbox {job} on port {port}, children reaped and device removed"
    );
}
