use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{HostArch, LeaderTerm};

use crate::harness::{TempDir, default_probe, join_worker};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-scheduler");
        Self(Some(child))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && let Ok(addr) = content.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("scheduler did not write addr file {}", path.display());
}

#[test]
fn cli_binary_standalone_log_mode_and_custom_lease_flags() {
    let tmp = TempDir::new("rvisor-sched-cli-remote");
    let shard_log = ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(1)).expect("open shard log");
    let log_server =
        LogServer::bind("127.0.0.1:0", SharedShardLog::new(shard_log)).expect("bind LogServer");
    let log_addr = log_server.local_addr();
    let addr_file = tmp.0.join("sched.addr");

    let mut sched = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--log")
            .arg(log_addr.to_string())
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--lease-duration-ms")
            .arg("15000")
            .arg("--fence-margin-ms")
            .arg("2500"),
    );

    let sched_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));

    let stdout = sched.0.as_mut().unwrap().stdout.take().unwrap();
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read listening line");
    assert_eq!(line.trim(), format!("listening={sched_addr}"));

    let (_w_stream, w_join) = join_worker(
        sched_addr,
        "cli-remote-worker",
        default_probe(HostArch::X86_64, false),
    );
    assert_eq!(w_join.lease_duration_ms, 15_000);
    assert_eq!(w_join.fence_margin_ms, 2_500);
    assert_ne!(w_join.worker_id, 0);
    assert_ne!(w_join.lease_term.0, 0);

    // Confirm invalid CLI fence_margin_ms >= lease_duration_ms exits non-zero.
    let bad = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--log")
        .arg(log_addr.to_string())
        .arg("--lease-duration-ms")
        .arg("5000")
        .arg("--fence-margin-ms")
        .arg("5000")
        .output()
        .expect("run invalid cli");
    assert!(!bad.status.success());

    // Confirm overflow lease_duration_ms exits non-zero (non-optional Instant guardrail).
    let overflow = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--log")
        .arg(log_addr.to_string())
        .arg("--lease-duration-ms")
        .arg(u64::MAX.to_string())
        .arg("--fence-margin-ms")
        .arg("5000")
        .output()
        .expect("run overflow cli");
    assert!(!overflow.status.success());
}

#[test]
fn tunnel_key_is_shared_across_workers_and_rejoins_and_distinct_across_schedulers() {
    let sched1 = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start sched1");
    let probe = default_probe(HostArch::X86_64, false);

    let (w1, join1) = join_worker(sched1.local_addr(), "tk-worker-a", probe.clone());
    let (_w2, join2) = join_worker(sched1.local_addr(), "tk-worker-b", probe.clone());
    assert_ne!(join1.tunnel_key, [0u8; 32], "tunnel key must be non-zero");
    assert_eq!(
        join1.tunnel_key, join2.tunnel_key,
        "two workers joining one scheduler must receive the same tunnel key"
    );

    drop(w1);
    let (_w1_rejoin, join1_again) = join_worker(sched1.local_addr(), "tk-worker-a", probe.clone());
    assert_eq!(join1_again.worker_id, join1.worker_id);
    assert_eq!(
        join1_again.tunnel_key, join1.tunnel_key,
        "same worker rejoining must receive the same tunnel key"
    );

    let sched2 = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start sched2");
    let (_w3, join_other) = join_worker(sched2.local_addr(), "tk-worker-c", probe);
    assert_ne!(join_other.tunnel_key, [0u8; 32]);
    assert_ne!(
        join_other.tunnel_key, join1.tunnel_key,
        "distinct schedulers without a configured key must draw different keys"
    );
}

#[test]
fn cli_binary_tunnel_key_file_issues_configured_key_and_rejects_malformed_files() {
    fn encode_hex(bytes: &[u8], upper: bool) -> String {
        let alphabet: &[u8; 16] = if upper {
            b"0123456789ABCDEF"
        } else {
            b"0123456789abcdef"
        };
        let mut out = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            out.push(alphabet[(b >> 4) as usize] as char);
            out.push(alphabet[(b & 0x0f) as usize] as char);
        }
        out
    }

    let tmp = TempDir::new("rvisor-sched-tunnel-key");
    let probe = default_probe(HostArch::X86_64, false);

    // 1. Valid 64 lowercase hex chars + single trailing newline.
    let key_with_nl: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(11).wrapping_add(3));
    let hex_with_nl = encode_hex(&key_with_nl, false);
    let key_file_nl = tmp.0.join("tunnel-nl.key");
    fs::write(&key_file_nl, format!("{hex_with_nl}\n")).expect("write key_file_nl");

    let state_nl = tmp.0.join("state-nl");
    let addr_nl = tmp.0.join("sched-nl.addr");
    let mut sched_nl = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_nl)
            .arg("--addr-file")
            .arg(&addr_nl)
            .arg("--tunnel-key-file")
            .arg(&key_file_nl),
    );
    let sched_nl_addr = wait_for_addr_file(&addr_nl, Duration::from_secs(3));
    let addr_file_text = fs::read_to_string(&addr_nl).expect("read addr file");
    assert!(!addr_file_text.contains(&hex_with_nl));

    let stdout = sched_nl.0.as_mut().unwrap().stdout.take().unwrap();
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read listening line");
    assert_eq!(line.trim(), format!("listening={sched_nl_addr}"));
    assert!(!line.contains(&hex_with_nl));

    let (w1, join1) = join_worker(sched_nl_addr, "cli-tk-1", probe.clone());
    let (_w2, join2) = join_worker(sched_nl_addr, "cli-tk-2", probe.clone());
    assert_eq!(join1.tunnel_key, key_with_nl);
    assert_eq!(join2.tunnel_key, key_with_nl);
    drop(w1);
    let (_w1_again, join1_again) = join_worker(sched_nl_addr, "cli-tk-1", probe.clone());
    assert_eq!(join1_again.tunnel_key, key_with_nl);
    drop(sched_nl);

    // 2. Valid 64 uppercase hex chars without trailing newline.
    let key_no_nl: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(13).wrapping_add(5));
    let hex_no_nl = encode_hex(&key_no_nl, true);
    let key_file_no_nl = tmp.0.join("tunnel-no-nl.key");
    fs::write(&key_file_no_nl, &hex_no_nl).expect("write key_file_no_nl");

    let state_no_nl = tmp.0.join("state-no-nl");
    let addr_no_nl = tmp.0.join("sched-no-nl.addr");
    let _sched_no_nl = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_no_nl)
            .arg("--addr-file")
            .arg(&addr_no_nl)
            .arg("--tunnel-key-file")
            .arg(&key_file_no_nl),
    );
    let sched_no_nl_addr = wait_for_addr_file(&addr_no_nl, Duration::from_secs(3));
    let (_w3, join3) = join_worker(sched_no_nl_addr, "cli-tk-3", probe);
    assert_eq!(join3.tunnel_key, key_no_nl);

    // 3. Unreadable and malformed key files must fail at startup, name the flag and path,
    //    and never echo the file contents.
    let state_bad = tmp.0.join("state-bad");
    let run_bad = |path: &Path, secret_marker: Option<&str>, label: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_bad)
            .arg("--tunnel-key-file")
            .arg(path)
            .output()
            .expect("run scheduler with bad tunnel key file");
        assert!(
            !out.status.success(),
            "{label}: expected non-zero exit, got {:?}",
            out.status
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let path_str = path.display().to_string();
        assert!(
            stderr.contains("--tunnel-key-file"),
            "{label}: stderr must name --tunnel-key-file, got: {stderr}"
        );
        assert!(
            stderr.contains(&path_str),
            "{label}: stderr must name path {path_str}, got: {stderr}"
        );
        if let Some(marker) = secret_marker {
            assert!(
                !stderr.contains(marker) && !stdout.contains(marker),
                "{label}: output must not leak key contents; stderr={stderr:?} stdout={stdout:?}"
            );
        }
    };

    let missing_path = tmp.0.join("does-not-exist.key");
    run_bad(&missing_path, None, "missing file");

    let dir_path = tmp.0.join("is-a-dir");
    fs::create_dir_all(&dir_path).expect("create dir");
    run_bad(&dir_path, None, "directory path");

    let sample_prefix = &hex_with_nl[..16];
    let bad_cases: Vec<(&str, Vec<u8>, Option<&str>)> = vec![
        ("empty", Vec::new(), None),
        (
            "too-short",
            hex_with_nl.as_bytes()[..63].to_vec(),
            Some(sample_prefix),
        ),
        (
            "too-long",
            format!("{hex_with_nl}a").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "two-newlines",
            format!("{hex_with_nl}\n\n").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "crlf",
            format!("{hex_with_nl}\r\n").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "leading-space",
            format!(" {hex_with_nl}").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "trailing-space",
            format!("{hex_with_nl} \n").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "non-hex",
            format!("{}g\n", &hex_with_nl[..63]).into_bytes(),
            Some(sample_prefix),
        ),
        ("non-utf8", vec![0xffu8; 64], None),
        ("all-zeros", "0".repeat(64).into_bytes(), Some("00000000")),
        (
            "all-zeros-nl",
            format!("{}\n", "0".repeat(64)).into_bytes(),
            Some("00000000"),
        ),
    ];

    for (name, bytes, marker) in bad_cases {
        let p = tmp.0.join(format!("bad-{name}.key"));
        fs::write(&p, bytes).expect("write bad key file");
        run_bad(&p, marker, name);
    }

    // 4. --help lists the flag and documents multi-scheduler sharing.
    let help = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(help.status.success());
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help_stdout.contains("--tunnel-key-file"), "{help_stdout}");
    assert!(
        help_stdout.contains("more than one scheduler process"),
        "{help_stdout}"
    );
}
