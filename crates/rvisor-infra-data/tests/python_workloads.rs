#![forbid(unsafe_code)]

//! Integration tests driving `crates/rvisor-infra-data/workloads` (`data_workloads`)
//! against the reference adapter self-test suite and a live 3-node Raft cluster under
//! leader crash failover.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::{CreateOrOpenReq, DataClient, DataError, ObjectKind};

const BIN: &str = env!("CARGO_BIN_EXE_rvisor-infra-data");
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const LEADER_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const PRE_KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(45);
const WORKLOAD_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

const ALL_WORKLOADS: [&str; 8] = [
    "dict_rw",
    "dict_hot",
    "queue_mpmc",
    "queue_revisions",
    "counter_contend",
    "lock_fencing",
    "ring_fanout",
    "future_wakeup",
];

// ---------------------------------------------------------------------------
// Isolation helpers (TempDir + RAII ChildGuard, never killing by process name)
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "rvisor-data-pywl-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard {
    child: Child,
    exit: Option<ExitStatus>,
    stdout_path: Option<PathBuf>,
    stderr_path: PathBuf,
}

impl ChildGuard {
    fn spawn_server(mut cmd: Command, stderr_path: PathBuf) -> Self {
        let log = fs::File::create(&stderr_path).expect("create server stderr log");
        let child = cmd
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn rvisor-infra-data");
        Self {
            child,
            exit: None,
            stdout_path: None,
            stderr_path,
        }
    }

    fn spawn_logged(mut cmd: Command, stdout_path: PathBuf, stderr_path: PathBuf) -> Self {
        let out_file = fs::File::create(&stdout_path).expect("create child stdout log");
        let err_file = fs::File::create(&stderr_path).expect("create child stderr log");
        let child = cmd
            .stdout(out_file)
            .stderr(err_file)
            .spawn()
            .expect("spawn child process");
        Self {
            child,
            exit: None,
            stdout_path: Some(stdout_path),
            stderr_path,
        }
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait().expect("try_wait child");
        }
        self.exit
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while self.exited().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        self.exit
    }

    fn kill_and_reap(&mut self) {
        if self.exited().is_none() {
            let _ = self.child.kill();
            self.exit = self.child.wait().ok();
        }
    }

    fn stdout(&self) -> String {
        self.stdout_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .unwrap_or_default()
    }

    fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn python3_cmd() -> Command {
    let mut cmd = Command::new("python3");
    cmd.env("PYTHONDONTWRITEBYTECODE", "1");
    cmd
}

fn require_python3() {
    let status = python3_cmd()
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => panic!("python3 is required on PATH for python_workloads tests (exit={s})"),
        Err(err) => {
            panic!("python3 is not available on PATH (required by python_workloads tests): {err}")
        }
    }
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn repo_root() -> PathBuf {
    manifest_dir()
        .parent()
        .and_then(Path::parent)
        .expect("workspace root two levels above CARGO_MANIFEST_DIR")
        .to_path_buf()
}

fn workloads_dir() -> PathBuf {
    manifest_dir().join("workloads")
}

fn wait_for<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn published_addr(proc: &mut ChildGuard, addr_file: &Path) -> Option<String> {
    wait_for("published addr file", STARTUP_TIMEOUT, || {
        if let Ok(s) = fs::read_to_string(addr_file)
            && !s.trim().is_empty()
        {
            return Some(Some(s.trim().to_owned()));
        }
        proc.exited().map(|_| None)
    })
}

// ---------------------------------------------------------------------------
// 3-node Raft cluster helper
// ---------------------------------------------------------------------------

struct RaftMember {
    id: u64,
    proc: ChildGuard,
    client_addr: String,
}

struct RaftCluster {
    _dir: TempDir,
    members: Vec<RaftMember>,
}

impl RaftCluster {
    fn start(label: &str) -> Self {
        let dir = TempDir::new(label);
        let file = |id: u64, kind: &str| dir.path().join(format!("node-{id}.{kind}"));
        let ids = [1u64, 2, 3];
        let mut procs: Vec<ChildGuard> = ids
            .iter()
            .map(|&id| {
                let mut cmd = Command::new(BIN);
                cmd.arg("--node-id")
                    .arg(id.to_string())
                    .arg("--state-dir")
                    .arg(dir.path().join(format!("state-{id}")))
                    .args(["--durability", "buffered", "--region", "us-east"])
                    .arg("--addr-file")
                    .arg(file(id, "addr"))
                    .arg("--raft-addr-file")
                    .arg(file(id, "raft"));
                for peer in ids.iter().filter(|&&p| p != id) {
                    cmd.arg("--raft-peer").arg(format!(
                        "{peer}=@{},@{}",
                        file(*peer, "raft").display(),
                        file(*peer, "addr").display(),
                    ));
                }
                ChildGuard::spawn_server(cmd, file(id, "stderr"))
            })
            .collect();

        let members = ids
            .iter()
            .zip(procs.drain(..))
            .map(|(&id, mut proc)| {
                let client_addr = published_addr(&mut proc, &file(id, "addr"))
                    .unwrap_or_else(|| panic!("node {id} exited early: {}", proc.stderr()));
                let _raft_addr = published_addr(&mut proc, &file(id, "raft"))
                    .unwrap_or_else(|| panic!("node {id} exited early: {}", proc.stderr()));
                RaftMember {
                    id,
                    proc,
                    client_addr,
                }
            })
            .collect();

        Self { _dir: dir, members }
    }

    fn client_addrs(&self) -> Vec<String> {
        self.members.iter().map(|m| m.client_addr.clone()).collect()
    }

    fn stderr_dump(&self) -> String {
        self.members
            .iter()
            .map(|m| {
                format!(
                    "--- node {} ({}) ---\n{}",
                    m.id,
                    m.client_addr,
                    m.proc.stderr()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn find_leader(addrs: &[String], timeout: Duration) -> usize {
    let deadline = Instant::now() + timeout;
    let mut target = 0usize;
    let req = CreateOrOpenReq::named(ObjectKind::Counter, "probe", "leader-probe");
    loop {
        if let Ok(mut cli) = DataClient::connect_str(&addrs[target]) {
            let io_t = Some(Duration::from_secs(5));
            let _ = cli.set_timeouts(io_t, io_t);
            match cli.create_or_open(&req) {
                Ok(desc) => {
                    if cli.counter_get(desc.object_id, false).is_ok() {
                        return target;
                    }
                    target = (target + 1) % addrs.len();
                }
                Err(DataError::NotLeader { leader_addr, .. }) => {
                    if let Some(idx) = addrs.iter().position(|a| *a == leader_addr)
                        && idx != target
                    {
                        target = idx;
                    } else {
                        target = (target + 1) % addrs.len();
                    }
                }
                Err(_) => target = (target + 1) % addrs.len(),
            }
        } else {
            target = (target + 1) % addrs.len();
        }
        assert!(
            Instant::now() < deadline,
            "timed out finding Raft leader across {addrs:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn count_acked_lines(path: &Path) -> u64 {
    let Ok(contents) = fs::read_to_string(path) else {
        return 0;
    };
    contents
        .lines()
        .filter(|line| line.contains("\"outcome\":\"ok\""))
        .count() as u64
}

fn parse_result_lines(stdout: &str) -> HashMap<String, HashMap<String, String>> {
    let mut rows = HashMap::new();
    for line in stdout.lines() {
        let Some(rest) = line.strip_prefix("RESULT ") else {
            continue;
        };
        let mut fields = HashMap::new();
        for tok in rest.split_whitespace() {
            if let Some((k, v)) = tok.split_once('=') {
                fields.insert(k.to_owned(), v.to_owned());
            }
        }
        if let Some(wl) = fields.get("workload").cloned() {
            rows.insert(wl, fields);
        }
    }
    rows
}

fn field_u64(row: &HashMap<String, String>, key: &str, wl: &str) -> u64 {
    row.get(key)
        .unwrap_or_else(|| panic!("missing field `{key}` in RESULT row for {wl}: {row:?}"))
        .parse::<u64>()
        .unwrap_or_else(|e| panic!("bad u64 for `{key}` in RESULT row for {wl}: {e}"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn python_workload_checker_self_test() {
    require_python3();
    let wl_dir = workloads_dir();
    let output = python3_cmd()
        .args(["-m", "unittest", "discover", "-s"])
        .arg(&wl_dir)
        .args(["-p", "test_*.py", "-v"])
        .output()
        .expect("run python3 unittest discover");

    assert!(
        output.status.success(),
        "python_workload_checker_self_test failed (status={}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn python_workloads_three_node_raft_leader_kill() {
    require_python3();

    let mut cluster = RaftCluster::start("raft-kill");
    let addrs = cluster.client_addrs();
    let initial_leader = find_leader(&addrs, LEADER_WAIT_TIMEOUT);
    eprintln!(
        "python_workloads: initial leader is node {} ({})",
        cluster.members[initial_leader].id, addrs[initial_leader]
    );

    let run_dir = TempDir::new("run");
    let out_dir = run_dir.path().join("out");
    fs::create_dir_all(&out_dir).expect("create out dir");
    let mark_file = run_dir.path().join("kill.mark");

    let py_path = env::join_paths([workloads_dir(), repo_root().join("python").join("src")])
        .expect("join PYTHONPATH");
    let urls_csv = addrs.join(",");
    let workloads_csv = ALL_WORKLOADS.join(",");

    let mut cmd = python3_cmd();
    cmd.env("PYTHONPATH", &py_path)
        .args(["-m", "data_workloads", "run"])
        .args(["--adapter", "rvisor"])
        .args(["--urls", &urls_csv])
        .args(["--workloads", &workloads_csv])
        .arg("--parallel-workloads")
        .args(["--clients", "2"])
        .args(["--duration", "60"])
        .args(["--post-mark-duration", "12"])
        .args(["--queue-visibility-timeout", "2"])
        .args(["--payload-bytes", "64"])
        .args(["--lock-ttl", "0.2"])
        .args(["--lock-acquire-timeout", "1.5"])
        .args(["--stall-prob", "0.35"])
        .args(["--ring-cursor-mode", "both"])
        .args(["--timeout", "10"])
        .args(["--open-timeout", "30"])
        .arg("--mark-file")
        .arg(&mark_file)
        .arg("--out-dir")
        .arg(&out_dir);

    let mut py_proc = ChildGuard::spawn_logged(
        cmd,
        run_dir.path().join("python.stdout"),
        run_dir.path().join("python.stderr"),
    );

    // Wait until every workload has acknowledged at least 2 ops before killing the leader.
    let pre_kill_counts: HashMap<&str, u64> = wait_for(
        "pre-kill acknowledged ops across all workloads",
        PRE_KILL_WAIT_TIMEOUT,
        || {
            if let Some(status) = py_proc.exited() {
                panic!(
                    "python workload runner exited before leader kill (status={status}):\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- cluster ---\n{}",
                    py_proc.stdout(),
                    py_proc.stderr(),
                    cluster.stderr_dump(),
                );
            }
            let mut counts = HashMap::with_capacity(ALL_WORKLOADS.len());
            for &wl in &ALL_WORKLOADS {
                let c = count_acked_lines(&out_dir.join(format!("{wl}.jsonl")));
                if c < 2 {
                    return None;
                }
                counts.insert(wl, c);
            }
            Some(counts)
        },
    );

    let leader_idx = find_leader(&addrs, LEADER_WAIT_TIMEOUT);
    eprintln!(
        "python_workloads: killing leader node {} ({}) after pre_kill_counts={:?}",
        cluster.members[leader_idx].id, addrs[leader_idx], pre_kill_counts
    );
    cluster.members[leader_idx].proc.kill_and_reap();
    fs::write(&mark_file, "kill\n").expect("write kill mark file");

    let status = py_proc.wait_exit(WORKLOAD_WAIT_TIMEOUT).unwrap_or_else(|| {
        panic!(
            "python workload runner did not finish within {WORKLOAD_WAIT_TIMEOUT:?}:\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- cluster ---\n{}",
            py_proc.stdout(),
            py_proc.stderr(),
            cluster.stderr_dump(),
        )
    });

    let py_stdout = py_proc.stdout();
    let py_stderr = py_proc.stderr();
    assert!(
        status.success(),
        "python workload runner/checker failed (status={status}):\n--- stdout ---\n{py_stdout}\n--- stderr ---\n{py_stderr}\n--- cluster ---\n{}",
        cluster.stderr_dump(),
    );

    let rows = parse_result_lines(&py_stdout);
    for &wl in &ALL_WORKLOADS {
        let row = rows
            .get(wl)
            .unwrap_or_else(|| panic!("missing RESULT line for {wl}:\n{py_stdout}"));
        assert_eq!(
            row.get("runtime").map(String::as_str),
            Some("rvisor"),
            "workload {wl} missing runtime=rvisor:\n{py_stdout}"
        );
        let violations = field_u64(row, "violations", wl);
        let ok = field_u64(row, "ok", wl);
        let rejected = field_u64(row, "rejected", wl);
        let ambiguous = field_u64(row, "ambiguous", wl);
        let before = field_u64(row, "ok_before_mark", wl);
        let after = field_u64(row, "ok_after_mark", wl);
        eprintln!(
            "python_workloads: {wl} ok={ok} before_mark={before} after_mark={after} rejected={rejected} ambiguous={ambiguous} violations={violations}"
        );
        assert_eq!(
            violations, 0,
            "workload {wl} had violations:\n{py_stdout}\n{py_stderr}"
        );
        assert!(
            before > 0 && after > 0,
            "workload {wl} did not span leader kill (before_mark={before}, after_mark={after}):\n{py_stdout}"
        );
    }

    let lock_row = &rows["lock_fencing"];
    let stale_refused = field_u64(lock_row, "stale_writes_refused", "lock_fencing");
    let takeovers = field_u64(lock_row, "lock_takeovers", "lock_fencing");
    eprintln!(
        "python_workloads: lock_fencing stale_writes_refused={stale_refused} lock_takeovers={takeovers}"
    );
    assert!(
        stale_refused > 0 || takeovers > 0,
        "expected stale_writes_refused > 0 or lock_takeovers > 0:\n{py_stdout}"
    );

    let ring_row = &rows["ring_fanout"];
    let ring_redelivered = field_u64(ring_row, "ring_redelivered", "ring_fanout");
    eprintln!("python_workloads: ring_fanout ring_redelivered={ring_redelivered}");
}

fn start_single_node(dir: &TempDir) -> (ChildGuard, String) {
    let addr_file = dir.path().join("node-1.addr");
    let mut srv_cmd = Command::new(BIN);
    srv_cmd
        .args(["--node-id", "1"])
        .arg("--state-dir")
        .arg(dir.path().join("state-1"))
        .args(["--durability", "buffered", "--region", "us-east"])
        .arg("--addr-file")
        .arg(&addr_file);
    let mut server = ChildGuard::spawn_server(srv_cmd, dir.path().join("node-1.stderr"));
    let addr = published_addr(&mut server, &addr_file)
        .unwrap_or_else(|| panic!("single node exited early: {}", server.stderr()));
    // The address is published before the node has elected itself.
    find_leader(std::slice::from_ref(&addr), LEADER_WAIT_TIMEOUT);
    (server, addr)
}

#[test]
fn a_started_single_node_accepts_a_create() {
    let dir = TempDir::new("single-node-ready");
    let (_server, addr) = start_single_node(&dir);
    let mut cli = DataClient::connect_str(&addr).expect("connect to the single node");
    let req = CreateOrOpenReq::named(ObjectKind::Counter, "ready", "first");
    cli.create_or_open(&req)
        .expect("a create right after start");
}

fn future_wakeup_processes(mode: &str) {
    let dir = TempDir::new("future-wakeup");
    let (_server, addr) = start_single_node(&dir);
    let pythonpath = env::join_paths([workloads_dir(), repo_root().join("python/src")]).unwrap();
    let spawn = |role: &str| {
        let mut cmd = python3_cmd();
        cmd.current_dir(dir.path())
            .env("PYTHONPATH", &pythonpath)
            .arg(workloads_dir().join("tests/future_process.py"))
            .args([role, mode, &addr]);
        ChildGuard::spawn_logged(
            cmd,
            dir.path().join(format!("{role}.stdout")),
            dir.path().join(format!("{role}.stderr")),
        )
    };
    let finish = |proc: &mut ChildGuard| {
        let status = proc.wait_exit(WORKLOAD_WAIT_TIMEOUT);
        assert!(
            status.is_some_and(|s| s.success()),
            "future {mode}: {status:?}\n{}\n{}",
            proc.stdout(),
            proc.stderr()
        );
    };
    let mut resolver = spawn("resolver");
    let mut waiters = spawn("waiters");
    finish(&mut resolver);
    finish(&mut waiters);
    let mut checker = spawn("check");
    finish(&mut checker);
    let stdout = checker.stdout();
    let fanouts: Vec<_> = stdout
        .lines()
        .filter(|s| s.starts_with("FANOUT "))
        .collect();
    let expected: &[&str] = if mode == "resolved" {
        &[
            "FANOUT 1 successful_wakeups=1 timeouts=0",
            "FANOUT 8 successful_wakeups=8 timeouts=0",
            "FANOUT 64 successful_wakeups=64 timeouts=0",
        ]
    } else {
        &["FANOUT 8 successful_wakeups=0 timeouts=8"]
    };
    assert_eq!(fanouts, expected, "future {mode}: {stdout}");
    eprintln!("future {mode}: {}", stdout.lines().last().unwrap());
}

#[test]
fn future_wakeup_across_processes() {
    future_wakeup_processes("resolved");
}

#[test]
fn future_wakeup_unresolved_times_out() {
    future_wakeup_processes("pending");
}

#[test]
fn python_workloads_single_node_dict_hot_and_queue_ack_modes() {
    require_python3();

    let dir = TempDir::new("single-node");
    let (server, addr) = start_single_node(&dir);

    let py_path = env::join_paths([workloads_dir(), repo_root().join("python").join("src")])
        .expect("join PYTHONPATH");

    let cases: [(&str, &str, &[&str], &str); 4] = [
        ("dict-hot-1", "dict_hot", &["--hot-keys", "1"], "claim_ack"),
        ("dict-hot-4", "dict_hot", &["--hot-keys", "4"], "claim_ack"),
        (
            "queue-explicit",
            "queue_mpmc",
            &["--queue-ack", "explicit"],
            "claim_ack",
        ),
        (
            "queue-auto",
            "queue_mpmc",
            &["--queue-ack", "auto"],
            "one_call",
        ),
    ];

    for (label, wl, extra_args, expected_removal) in cases {
        let out_dir = dir.path().join(format!("out-{label}"));
        fs::create_dir_all(&out_dir).expect("create case out dir");
        let mut cmd = python3_cmd();
        cmd.env("PYTHONPATH", &py_path)
            .args(["-m", "data_workloads", "run"])
            .args(["--adapter", "rvisor"])
            .args(["--urls", &addr])
            .args(["--workloads", wl])
            .args(["--clients", "4"])
            .args(["--ops", "30"])
            .args(["--payload-bytes", "64"])
            .args(["--queue-visibility-timeout", "2"])
            .args(["--timeout", "10"])
            .args(["--open-timeout", "30"])
            .args(extra_args)
            .arg("--out-dir")
            .arg(&out_dir);

        let mut py_proc = ChildGuard::spawn_logged(
            cmd,
            dir.path().join(format!("{label}.stdout")),
            dir.path().join(format!("{label}.stderr")),
        );
        let status = py_proc.wait_exit(WORKLOAD_WAIT_TIMEOUT).unwrap_or_else(|| {
            panic!(
                "single-node case {label} timed out:\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- server ---\n{}",
                py_proc.stdout(),
                py_proc.stderr(),
                server.stderr(),
            )
        });
        let py_stdout = py_proc.stdout();
        let py_stderr = py_proc.stderr();
        assert!(
            status.success(),
            "single-node case {label} failed (status={status}):\n--- stdout ---\n{py_stdout}\n--- stderr ---\n{py_stderr}\n--- server ---\n{}",
            server.stderr(),
        );
        let rows = parse_result_lines(&py_stdout);
        let row = rows
            .get(wl)
            .unwrap_or_else(|| panic!("missing RESULT line for {wl} in {label}:\n{py_stdout}"));
        assert_eq!(row.get("runtime").map(String::as_str), Some("rvisor"));
        assert_eq!(
            row.get("queue_removal").map(String::as_str),
            Some(expected_removal),
            "case {label} unexpected queue_removal:\n{py_stdout}"
        );
        assert_eq!(field_u64(row, "violations", wl), 0, "{py_stdout}");
        assert_eq!(field_u64(row, "incomplete", wl), 0, "{py_stdout}");
        assert!(field_u64(row, "ok", wl) > 0, "{py_stdout}");
    }
}

#[test]
fn python_workloads_three_node_raft_queue_auto_ack_leader_kill() {
    require_python3();

    let mut cluster = RaftCluster::start("raft-auto-ack");
    let addrs = cluster.client_addrs();
    let initial_leader = find_leader(&addrs, LEADER_WAIT_TIMEOUT);
    eprintln!(
        "python_workloads(auto-ack): initial leader is node {} ({})",
        cluster.members[initial_leader].id, addrs[initial_leader]
    );

    let run_dir = TempDir::new("run-auto-ack");
    let out_dir = run_dir.path().join("out");
    fs::create_dir_all(&out_dir).expect("create out dir");
    let mark_file = run_dir.path().join("kill.mark");

    let py_path = env::join_paths([workloads_dir(), repo_root().join("python").join("src")])
        .expect("join PYTHONPATH");
    let urls_csv = addrs.join(",");

    let mut cmd = python3_cmd();
    cmd.env("PYTHONPATH", &py_path)
        .args(["-m", "data_workloads", "run"])
        .args(["--adapter", "rvisor"])
        .args(["--urls", &urls_csv])
        .args(["--workloads", "queue_mpmc"])
        .args(["--queue-ack", "auto"])
        .args(["--clients", "4"])
        .args(["--duration", "60"])
        .args(["--post-mark-duration", "10"])
        .args(["--queue-visibility-timeout", "2"])
        .args(["--payload-bytes", "64"])
        .args(["--timeout", "10"])
        .args(["--open-timeout", "30"])
        .arg("--mark-file")
        .arg(&mark_file)
        .arg("--out-dir")
        .arg(&out_dir);

    let mut py_proc = ChildGuard::spawn_logged(
        cmd,
        run_dir.path().join("python.stdout"),
        run_dir.path().join("python.stderr"),
    );

    let pre_kill = wait_for(
        "pre-kill acknowledged queue_mpmc ops (auto-ack)",
        PRE_KILL_WAIT_TIMEOUT,
        || {
            if let Some(status) = py_proc.exited() {
                panic!(
                    "queue_mpmc auto-ack runner exited before leader kill (status={status}):\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- cluster ---\n{}",
                    py_proc.stdout(),
                    py_proc.stderr(),
                    cluster.stderr_dump(),
                );
            }
            let c = count_acked_lines(&out_dir.join("queue_mpmc.jsonl"));
            (c >= 2).then_some(c)
        },
    );

    let leader_idx = find_leader(&addrs, LEADER_WAIT_TIMEOUT);
    eprintln!(
        "python_workloads(auto-ack): killing leader node {} ({}) after pre_kill={pre_kill}",
        cluster.members[leader_idx].id, addrs[leader_idx]
    );
    cluster.members[leader_idx].proc.kill_and_reap();
    fs::write(&mark_file, "kill\n").expect("write kill mark file");

    let status = py_proc.wait_exit(WORKLOAD_WAIT_TIMEOUT).unwrap_or_else(|| {
        panic!(
            "queue_mpmc auto-ack runner did not finish within {WORKLOAD_WAIT_TIMEOUT:?}:\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- cluster ---\n{}",
            py_proc.stdout(),
            py_proc.stderr(),
            cluster.stderr_dump(),
        )
    });

    let py_stdout = py_proc.stdout();
    let py_stderr = py_proc.stderr();
    assert!(
        status.success(),
        "queue_mpmc auto-ack runner/checker failed (status={status}):\n--- stdout ---\n{py_stdout}\n--- stderr ---\n{py_stderr}\n--- cluster ---\n{}",
        cluster.stderr_dump(),
    );

    let rows = parse_result_lines(&py_stdout);
    let row = rows
        .get("queue_mpmc")
        .unwrap_or_else(|| panic!("missing RESULT line for queue_mpmc:\n{py_stdout}"));
    assert_eq!(row.get("runtime").map(String::as_str), Some("rvisor"));
    assert_eq!(
        row.get("queue_removal").map(String::as_str),
        Some("one_call"),
        "expected queue_removal=one_call:\n{py_stdout}"
    );
    assert_eq!(field_u64(row, "violations", "queue_mpmc"), 0, "{py_stdout}");
    assert_eq!(field_u64(row, "incomplete", "queue_mpmc"), 0, "{py_stdout}");
    let before = field_u64(row, "ok_before_mark", "queue_mpmc");
    let after = field_u64(row, "ok_after_mark", "queue_mpmc");
    assert!(
        before > 0 && after > 0,
        "queue_mpmc(auto-ack) did not span leader kill (before_mark={before}, after_mark={after}):\n{py_stdout}"
    );
}

// ---------------------------------------------------------------------------
// `workloads/cross_host_run.py`, with every "host" being this machine
// ---------------------------------------------------------------------------

/// A directory holding an `ssh` that drops its options and destination and runs the command here.
#[cfg(target_os = "linux")]
fn stub_ssh_dir(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).expect("create stub bin dir");
    let ssh = bin.join("ssh");
    let script =
        "#!/bin/sh\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift 2\nexec sh -c \"$*\"\n";
    fs::write(&ssh, script).expect("write stub ssh");
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).expect("chmod stub ssh");
    bin
}

/// The script, asked to stop (so that it stops what it started) if the test ends while it runs.
#[cfg(target_os = "linux")]
struct CrossHostRun(ChildGuard);

#[cfg(target_os = "linux")]
impl CrossHostRun {
    fn start(dir: &Path, label: &str, node_bin: &str, kill_after: &str) -> Self {
        let paths = env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
        let path = env::join_paths(std::iter::once(stub_ssh_dir(dir)).chain(paths)).expect("PATH");
        let mut cmd = python3_cmd();
        cmd.env("PATH", path)
            .arg(workloads_dir().join("cross_host_run.py"))
            .args(["--node", "a@n1=127.0.0.1", "--node", "a@n2=127.0.0.2"])
            .args(["--node", "a@n3=127.0.0.3", "--client", "a@c"])
            .args(["--node-bin", node_bin, "--src"])
            .arg(repo_root())
            .arg("--work-dir")
            .arg(dir.join(label))
            .args([
                "--clients",
                "2",
                "--kill-after",
                kill_after,
                "--after-kill",
                "12",
            ])
            .args(["--drain-timeout", "20"]);
        Self(ChildGuard::spawn_logged(
            cmd,
            dir.join(format!("{label}.stdout")),
            dir.join(format!("{label}.stderr")),
        ))
    }

    fn terminate(&self) {
        let pid = self.0.child.id().to_string();
        let _ = Command::new("kill").args(["-TERM", &pid]).status();
    }

    fn exit_code(&mut self, timeout: Duration) -> i32 {
        let status = self.0.wait_exit(timeout).unwrap_or_else(|| {
            panic!(
                "cross_host_run.py did not finish within {timeout:?}:\n{}\n{}",
                self.0.stdout(),
                self.0.stderr()
            )
        });
        status.code().expect("exit code")
    }
}

#[cfg(target_os = "linux")]
impl Drop for CrossHostRun {
    fn drop(&mut self) {
        if self.0.exited().is_none() {
            self.terminate();
            self.0.wait_exit(Duration::from_secs(60));
        }
    }
}

/// The run directory's process directories, none of which may still have its recorded process.
#[cfg(target_os = "linux")]
fn cross_host_dirs_all_stopped(work_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for run_dir in fs::read_dir(work_dir).expect("read work dir") {
        for proc_dir in fs::read_dir(run_dir.unwrap().path()).expect("read run dir") {
            dirs.push(proc_dir.unwrap().path());
        }
    }
    for dir in &dirs {
        let rec = fs::read_to_string(dir.join("pid")).expect("pid file");
        let (pid, started) = rec.split_once(' ').expect("pid and start time");
        let runs = fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            let after_name = stat.rsplit_once(')').map(|(_, rest)| rest).unwrap_or("");
            after_name.split_whitespace().nth(19) == Some(started)
        });
        assert!(!runs, "{} still has its process {pid}", dir.display());
        assert!(
            !dir.join("state").exists(),
            "{} kept its state",
            dir.display()
        );
    }
    dirs
}

#[cfg(target_os = "linux")]
#[test]
fn cross_host_script_kills_the_leader_and_cleans_up_on_every_exit() {
    require_python3();
    let tmp = TempDir::new("cross-host");

    let mut clean = CrossHostRun::start(tmp.path(), "clean", BIN, "15");
    let code = clean.exit_code(Duration::from_secs(240));
    let (stdout, stderr) = (clean.0.stdout(), clean.0.stderr());
    assert_eq!(code, 0, "clean run:\n{stdout}\n{stderr}");
    assert!(stdout.contains("killed the leader"), "{stdout}");
    let rows = parse_result_lines(&stdout);
    for &wl in &ALL_WORKLOADS {
        let row = rows
            .get(wl)
            .unwrap_or_else(|| panic!("missing RESULT line for {wl}:\n{stdout}"));
        assert_eq!(field_u64(row, "violations", wl), 0, "{stdout}");
        assert_eq!(field_u64(row, "incomplete", wl), 0, "{stdout}");
        assert!(field_u64(row, "ok_before_mark", wl) > 0, "{stdout}");
        assert!(field_u64(row, "ok_after_mark", wl) > 0, "{stdout}");
    }
    assert_eq!(
        cross_host_dirs_all_stopped(&tmp.path().join("clean")).len(),
        4
    );

    // A node that cannot start is a failure of the run, not a result.
    let missing = tmp.path().join("no-such-binary");
    let mut bad = CrossHostRun::start(tmp.path(), "bad", missing.to_str().unwrap(), "15");
    let code = bad.exit_code(Duration::from_secs(120));
    let stderr = bad.0.stderr();
    assert_eq!(code, 2, "missing node binary:\n{stderr}");
    assert!(stderr.contains("node 1 is not running"), "{stderr}");
    assert_eq!(
        cross_host_dirs_all_stopped(&tmp.path().join("bad")).len(),
        3
    );

    // SIGTERM while the workloads run stops the nodes and the client.
    let mut term = CrossHostRun::start(tmp.path(), "term", BIN, "120");
    wait_for("the workloads to start", Duration::from_secs(120), || {
        assert!(
            term.0.exited().is_none(),
            "ended early:\n{}",
            term.0.stderr()
        );
        term.0.stdout().contains("workloads started").then_some(())
    });
    term.terminate();
    let code = term.exit_code(Duration::from_secs(120));
    assert_eq!(code, 2, "SIGTERM:\n{}", term.0.stderr());
    assert_eq!(
        cross_host_dirs_all_stopped(&tmp.path().join("term")).len(),
        4
    );
}
