#![forbid(unsafe_code)]

//! Integration tests driving `crates/rvisor-infra-data/workloads` (`data_workloads`)
//! against the reference adapter self-test suite and a live 3-node Raft cluster under
//! leader crash failover.

use std::collections::{BTreeMap, HashMap};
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
const PRE_KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const WORKLOAD_WAIT_TIMEOUT: Duration = Duration::from_secs(90);

const ALL_WORKLOADS: [&str; 5] = [
    "dict_rw",
    "queue_mpmc",
    "counter_contend",
    "lock_fencing",
    "ring_fanout",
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

fn require_python3() {
    let status = Command::new("python3")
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

/// Find the current Raft leader by creating/reading a probe object via linearizable RPC.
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
                Err(_) => {
                    target = (target + 1) % addrs.len();
                }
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

// ---------------------------------------------------------------------------
// Minimal dependency-free JSON parser for checker `summary.json`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(BTreeMap<String, JsonVal>),
}

impl JsonVal {
    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Num(n) if *n >= 0.0 => Some(*n as u64),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_arr(&self) -> Option<&[JsonVal]> {
        match self {
            Self::Arr(v) => Some(v),
            _ => None,
        }
    }

    fn as_obj(&self) -> Option<&BTreeMap<String, JsonVal>> {
        match self {
            Self::Obj(m) => Some(m),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&JsonVal> {
        self.as_obj()?.get(key)
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_val(&mut self) -> Result<JsonVal, String> {
        match self.peek().ok_or_else(|| "unexpected EOF".to_owned())? {
            b'{' => self.parse_obj(),
            b'[' => self.parse_arr(),
            b'"' => self.parse_str().map(JsonVal::Str),
            b't' => self.expect_lit(b"true").map(|()| JsonVal::Bool(true)),
            b'f' => self.expect_lit(b"false").map(|()| JsonVal::Bool(false)),
            b'n' => self.expect_lit(b"null").map(|()| JsonVal::Null),
            b'-' | b'0'..=b'9' => self.parse_num().map(JsonVal::Num),
            other => Err(format!(
                "unexpected byte '{}' at {}",
                other as char, self.pos
            )),
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        self.skip_ws();
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("expected literal at {}", self.pos))
        }
    }

    fn parse_str(&mut self) -> Result<String, String> {
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(format!("expected '\"' at {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self
                        .bytes
                        .get(self.pos)
                        .ok_or_else(|| "unterminated escape".to_owned())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(
                                self.bytes
                                    .get(self.pos..self.pos + 4)
                                    .ok_or_else(|| "short unicode escape".to_owned())?,
                            )
                            .map_err(|e| e.to_string())?;
                            self.pos += 4;
                            let cp = u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                            if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                            }
                        }
                        other => return Err(format!("invalid escape \\{}", other as char)),
                    }
                }
                _ => out.push(b as char),
            }
        }
        Err("unterminated string".to_owned())
    }

    fn parse_num(&mut self) -> Result<f64, String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|e| e.to_string())?;
        s.parse::<f64>()
            .map_err(|e| format!("bad number `{s}`: {e}"))
    }

    fn parse_arr(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_val()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                other => return Err(format!("expected ',' or ']' in array, got {other:?}")),
            }
        }
    }

    fn parse_obj(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(map));
        }
        loop {
            let k = self.parse_str()?;
            match self.peek() {
                Some(b':') => self.pos += 1,
                other => return Err(format!("expected ':' in object, got {other:?}")),
            }
            let v = self.parse_val()?;
            map.insert(k, v);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(map));
                }
                other => return Err(format!("expected ',' or '}}' in object, got {other:?}")),
            }
        }
    }
}

fn parse_json(input: &str) -> Result<JsonVal, String> {
    let mut p = JsonParser::new(input);
    let val = p.parse_val()?;
    if p.peek().is_some() {
        return Err(format!("trailing bytes at offset {}", p.pos));
    }
    Ok(val)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn python_workload_checker_self_test() {
    require_python3();
    let wl_dir = workloads_dir();
    let output = Command::new("python3")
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

    let py_path = env::join_paths([workloads_dir(), repo_root().join("python").join("src")])
        .expect("join PYTHONPATH");
    let urls_csv = addrs.join(",");
    let workloads_csv = ALL_WORKLOADS.join(",");

    let mut cmd = Command::new("python3");
    cmd.env("PYTHONPATH", &py_path)
        .args(["-m", "data_workloads", "run"])
        .args(["--adapter", "rvisor"])
        .args(["--urls", &urls_csv])
        .args(["--workloads", &workloads_csv])
        .arg("--parallel-workloads")
        .args(["--clients", "2"])
        .args(["--duration", "12"])
        .args(["--payload-bytes", "64"])
        .args(["--lock-ttl", "0.2"])
        .args(["--lock-acquire-timeout", "1.5"])
        .args(["--stall-prob", "0.35"])
        .args(["--timeout", "10"])
        .args(["--open-timeout", "30"])
        .arg("--out-dir")
        .arg(&out_dir);

    let mut py_proc = ChildGuard::spawn_logged(
        cmd,
        run_dir.path().join("python.stdout"),
        run_dir.path().join("python.stderr"),
    );

    // Wait until every workload has acknowledged at least 2 operations on disk before
    // killing the Raft leader so the failover spans all 5 workloads.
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

    let summary_path = out_dir.join("summary.json");
    let summary_raw = fs::read_to_string(&summary_path).unwrap_or_else(|e| {
        panic!(
            "missing summary.json at {}: {e}\nstdout={py_stdout}\nstderr={py_stderr}",
            summary_path.display()
        )
    });
    let summary = parse_json(&summary_raw)
        .unwrap_or_else(|e| panic!("failed to parse summary.json: {e}\nraw={summary_raw}"));

    assert_eq!(
        summary.get("ok").and_then(JsonVal::as_bool),
        Some(true),
        "checker summary reported ok != true:\n{summary_raw}"
    );
    assert_eq!(
        summary.get("total_violations").and_then(JsonVal::as_u64),
        Some(0),
        "checker reported violations:\n{summary_raw}"
    );

    let workloads = summary
        .get("workloads")
        .and_then(JsonVal::as_obj)
        .expect("summary.workloads object");

    for &wl in &ALL_WORKLOADS {
        let info = workloads
            .get(wl)
            .unwrap_or_else(|| panic!("missing workload {wl} in summary:\n{summary_raw}"));
        assert_eq!(
            info.get("violation_count").and_then(JsonVal::as_u64),
            Some(0),
            "workload {wl} reported violations:\n{summary_raw}"
        );
        assert!(
            info.get("violations")
                .and_then(JsonVal::as_arr)
                .is_some_and(|v| v.is_empty()),
            "workload {wl} violations array non-empty:\n{summary_raw}"
        );
        let ok_total = info
            .get("outcomes")
            .and_then(|o| o.get("ok"))
            .and_then(JsonVal::as_u64)
            .unwrap_or(0);
        let rejected = info
            .get("outcomes")
            .and_then(|o| o.get("rejected"))
            .and_then(JsonVal::as_u64)
            .unwrap_or(0);
        let ambiguous = info
            .get("outcomes")
            .and_then(|o| o.get("ambiguous"))
            .and_then(JsonVal::as_u64)
            .unwrap_or(0);
        let runtime_label = info
            .get("labels")
            .and_then(|l| l.get("runtime"))
            .and_then(JsonVal::as_str);
        assert_eq!(
            runtime_label,
            Some("rvisor"),
            "workload {wl} missing runtime=rvisor label:\n{summary_raw}"
        );
        let before = pre_kill_counts[wl];
        eprintln!(
            "python_workloads: {wl} before_kill={before} total_ok={ok_total} rejected={rejected} ambiguous={ambiguous}"
        );
        assert!(
            before > 0 && ok_total > before,
            "workload {wl} did not span leader kill (before={before}, total={ok_total}):\n{summary_raw}"
        );
    }

    let lock_metrics = workloads["lock_fencing"]
        .get("metrics")
        .expect("lock_fencing metrics");
    let stale_refused = lock_metrics
        .get("stale_writes_refused")
        .and_then(JsonVal::as_u64)
        .unwrap_or(0);
    let takeovers = lock_metrics
        .get("lock_takeovers")
        .and_then(JsonVal::as_u64)
        .unwrap_or(0);
    eprintln!(
        "python_workloads: lock_fencing stale_writes_refused={stale_refused} lock_takeovers={takeovers}"
    );
    assert!(
        stale_refused > 0 || takeovers > 0,
        "expected at least one stale write refusal or lock takeover in lock_fencing (stale_writes_refused={stale_refused}, lock_takeovers={takeovers}):\n{summary_raw}"
    );
}
