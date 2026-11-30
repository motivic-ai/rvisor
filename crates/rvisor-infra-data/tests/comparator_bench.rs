#![forbid(unsafe_code)]

//! Reproducible, zero-new-dependency comparator benchmark suite comparing `rvisor-infra-data`
//! directly against `valkey-server` (RESP2) and `nats-server` (Core & JetStream) in the same run
//! over TCP loopback (`127.0.0.1`).
//!
//! All three systems are launched as separate OS processes using ephemeral ports and PID-scoped
//! temporary directories cleaned up via RAII guards. Every benchmark test is marked `#[ignore]` so
//! default `cargo test --workspace` stays fast and green on hosts without external comparators.
//!
//! Run in release mode to reproduce `COMPARATOR_BENCHMARKS.md`:
//! ```sh
//! cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1
//! ```

use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::proto::{
    BinReader, BinWriter, FrameHeader, decode_error_payload, read_raw_frame, write_frame,
};
use rvisor_infra_data::{
    BoundAddress, CommitStats, Consistency, CreateOrOpenReq, DataClient, DataServer, DataService,
    DataServiceConfig, DurabilityMode, FLAG_DURABLE, ListenEndpoint, LocalWalDataLog, LockMode,
    OBJ_FLAG_SINGLE_READER, ObjectKind, Opcode, StatusCode, SystemClock, WalCommitter,
};

const IO_BUF_CAP: usize = 256 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

const VALKEY_FALLBACKS: &[&str] = &[
    "/usr/bin/valkey-server",
    "/usr/local/bin/valkey-server",
    "/usr/sbin/valkey-server",
];

const NATS_FALLBACKS: &[&str] = &[
    "/usr/sbin/nats-server",
    "/usr/bin/nats-server",
    "/usr/local/bin/nats-server",
];

const VALKEY_BOUNDED_INCR_LUA: &[u8] = b"local v = tonumber(redis.call('GET', KEYS[1]) or '0') + tonumber(ARGV[1]); if v < tonumber(ARGV[2]) or v > tonumber(ARGV[3]) then return redis.error_reply('BOUND') end; redis.call('SET', KEYS[1], v); return v";

const VALKEY_LOCK_RELEASE_LUA: &[u8] =
    b"if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) else return 0 end";

// ============================================================================
// Test Isolation & Process Lifecycle Guards
// ============================================================================

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            env::temp_dir().join(format!("rvisor-data-cmp-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_binary(name: &str, fallbacks: &[&str]) -> Option<PathBuf> {
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for &fb in fallbacks {
        let p = PathBuf::from(fb);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn open_log_stdio(path: &Path) -> (Stdio, Stdio) {
    let f = File::create(path).expect("create server log file");
    let f2 = f.try_clone().expect("clone server log file");
    (Stdio::from(f), Stdio::from(f2))
}

fn read_log_tail(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

// ============================================================================
// Server Launchers (Separate OS Processes over TCP Loopback 127.0.0.1)
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum RvisorMode {
    Memory,
    Buffered,
    Fdatasync,
    /// `fdatasync` with the group committer named in `RVISOR_DATA_WAL_COMMIT`.
    FdatasyncWith(WalCommitter),
}

impl RvisorMode {
    fn cli_arg(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Buffered => "buffered",
            Self::Fdatasync | Self::FdatasyncWith(_) => "fdatasync",
        }
    }
}

struct RvisorServerGuard {
    addr: SocketAddr,
    _child: ChildGuard,
    _tmp: TempDirGuard,
}

impl RvisorServerGuard {
    fn spawn(tag: &str, mode: RvisorMode) -> Self {
        let tmp = TempDirGuard::new(&format!("rvisor-{tag}"));
        let addr_file = tmp.path().join("addr.txt");
        let log_file = tmp.path().join("rvisor.log");
        let (stdout, stderr) = open_log_stdio(&log_file);

        let bin = env!("CARGO_BIN_EXE_rvisor-infra-data");
        let mut cmd = Command::new(bin);
        cmd.args([
            "--listen",
            "127.0.0.1:0",
            "--addr-file",
            addr_file.to_str().expect("utf8 addr file"),
            "--durability",
            mode.cli_arg(),
        ]);
        if mode != RvisorMode::Memory {
            let state_dir = tmp.path().join("state");
            fs::create_dir_all(&state_dir).expect("create rvisor state dir");
            cmd.args(["--state-dir", state_dir.to_str().expect("utf8 state dir")]);
        }
        match mode {
            RvisorMode::FdatasyncWith(c) => cmd.env("RVISOR_DATA_WAL_COMMIT", c.name()),
            _ => cmd.env_remove("RVISOR_DATA_WAL_COMMIT"),
        };
        cmd.stdin(Stdio::null()).stdout(stdout).stderr(stderr);

        let mut child = ChildGuard::new(cmd.spawn().expect("spawn rvisor"));
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let addr = loop {
            if let Ok(text) = fs::read_to_string(&addr_file) {
                let trimmed = text.trim();
                if let Ok(sa) = trimmed.parse::<SocketAddr>() {
                    break sa;
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                panic!(
                    "rvisor-infra-data exited prematurely ({status}):\n{}",
                    read_log_tail(&log_file)
                );
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for rvisor-infra-data addr file:\n{}",
                read_log_tail(&log_file)
            );
            thread::sleep(Duration::from_millis(10));
        };

        // Verify TCP ping readiness.
        loop {
            if let Ok(mut c) = DataClient::connect_tcp(addr)
                && c.ping(42).is_ok()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out pinging rvisor-infra-data at {addr}"
            );
            thread::sleep(Duration::from_millis(10));
        }

        Self {
            addr,
            _child: child,
            _tmp: tmp,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ValkeyMode {
    Memory,
    AofAlways,
}

struct ValkeyServerGuard {
    addr: SocketAddr,
    _child: ChildGuard,
    _tmp: TempDirGuard,
}

impl ValkeyServerGuard {
    fn spawn(bin: &Path, tag: &str, mode: ValkeyMode) -> Self {
        let mut last_err = String::new();
        for attempt in 0..6 {
            let tmp = TempDirGuard::new(&format!("valkey-{tag}-a{attempt}"));
            let log_file = tmp.path().join("valkey.log");
            let (stdout, stderr) = open_log_stdio(&log_file);

            let listener = TcpListener::bind("127.0.0.1:0").expect("pick ephemeral port");
            let port = listener.local_addr().expect("local_addr").port();
            drop(listener);

            let mut cmd = Command::new(bin);
            cmd.args([
                "--bind",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--dir",
                tmp.path().to_str().expect("utf8 tmp dir"),
                "--save",
                "",
                "--loglevel",
                "warning",
            ]);
            match mode {
                ValkeyMode::Memory => {
                    cmd.args(["--appendonly", "no"]);
                }
                ValkeyMode::AofAlways => {
                    cmd.args([
                        "--appendonly",
                        "yes",
                        "--appendfsync",
                        "always",
                        "--auto-aof-rewrite-percentage",
                        "0",
                    ]);
                }
            }
            cmd.stdin(Stdio::null()).stdout(stdout).stderr(stderr);

            let mut child = ChildGuard::new(cmd.spawn().expect("spawn valkey"));
            let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("socket addr");
            let deadline = Instant::now() + STARTUP_TIMEOUT;

            loop {
                if let Ok(mut c) = RespClient::connect(addr)
                    && c.ping().is_ok()
                {
                    return Self {
                        addr,
                        _child: child,
                        _tmp: tmp,
                    };
                }
                if let Ok(Some(status)) = child.try_wait() {
                    last_err = format!(
                        "valkey-server exited early ({status}) on attempt {attempt}:\n{}",
                        read_log_tail(&log_file)
                    );
                    break;
                }
                if Instant::now() >= deadline {
                    last_err = format!(
                        "timed out waiting for valkey-server on {addr}:\n{}",
                        read_log_tail(&log_file)
                    );
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        panic!("failed to start valkey-server after retries: {last_err}");
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum NatsMode {
    /// Standard JetStream CLI (`-js -sd <dir>`, default buffered `sync_interval: 2m`).
    Standard,
    /// JetStream configured with `sync_interval: always` (fsync per write).
    SyncAlways,
}

struct NatsServerGuard {
    addr: SocketAddr,
    _child: ChildGuard,
    _tmp: TempDirGuard,
}

impl NatsServerGuard {
    fn spawn(bin: &Path, tag: &str, mode: NatsMode) -> Self {
        let tmp = TempDirGuard::new(&format!("nats-{tag}"));
        let js_dir = tmp.path().join("js");
        fs::create_dir_all(&js_dir).expect("create js dir");
        let log_file = tmp.path().join("nats.log");
        let (stdout, stderr) = open_log_stdio(&log_file);

        let mut cmd = Command::new(bin);
        match mode {
            NatsMode::Standard => {
                cmd.args([
                    "-a",
                    "127.0.0.1",
                    "-p",
                    "-1",
                    "--ports_file_dir",
                    tmp.path().to_str().expect("utf8 ports dir"),
                    "-js",
                    "-sd",
                    js_dir.to_str().expect("utf8 js dir"),
                ]);
            }
            NatsMode::SyncAlways => {
                let conf_path = tmp.path().join("nats.conf");
                let conf = format!(
                    "host: 127.0.0.1\n\
                     port: -1\n\
                     ports_file_dir: \"{}\"\n\
                     jetstream {{\n\
                       store_dir: \"{}\"\n\
                       sync_interval: always\n\
                     }}\n",
                    tmp.path().display(),
                    js_dir.display()
                );
                fs::write(&conf_path, conf).expect("write nats.conf");
                cmd.args(["-c", conf_path.to_str().expect("utf8 conf path")]);
            }
        }
        cmd.stdin(Stdio::null()).stdout(stdout).stderr(stderr);

        let mut child = ChildGuard::new(cmd.spawn().expect("spawn nats-server"));
        let expected_ports = tmp.path().join(format!("nats-server_{}.ports", child.id()));
        let deadline = Instant::now() + STARTUP_TIMEOUT;

        let addr = loop {
            let content = fs::read_to_string(&expected_ports).ok().or_else(|| {
                fs::read_dir(tmp.path())
                    .ok()?
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .find(|p| p.extension().and_then(|s| s.to_str()) == Some("ports"))
                    .and_then(|p| fs::read_to_string(p).ok())
            });
            if let Some(json) = content
                && let Some(sa) = parse_nats_ports_json(&json)
            {
                break sa;
            }
            if let Ok(Some(status)) = child.try_wait() {
                panic!(
                    "nats-server exited prematurely ({status}):\n{}",
                    read_log_tail(&log_file)
                );
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for nats-server ports file:\n{}",
                read_log_tail(&log_file)
            );
            thread::sleep(Duration::from_millis(10));
        };

        // Wait until JetStream API responds cleanly to `$JS.API.INFO`.
        loop {
            if let Ok(mut c) = NatsClient::connect(addr)
                && c.js_info_ready().is_ok()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for JetStream readiness at {addr}:\n{}",
                read_log_tail(&log_file)
            );
            thread::sleep(Duration::from_millis(20));
        }

        Self {
            addr,
            _child: child,
            _tmp: tmp,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }
}

fn parse_nats_ports_json(json: &str) -> Option<SocketAddr> {
    let marker = "nats://";
    let start = json.find(marker)? + marker.len();
    let rest = &json[start..];
    let end = rest.find('"')?;
    rest[..end].parse::<SocketAddr>().ok()
}

// ============================================================================
// Pure-std Zero-Allocation-Hotpath RESP2 Client (for valkey-server)
// ============================================================================

struct RespClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    line_buf: Vec<u8>,
    bulk_buf: Vec<u8>,
}

impl RespClient {
    fn connect(addr: SocketAddr) -> Result<Self, String> {
        let stream = TcpStream::connect(addr).map_err(|e| format!("valkey connect {addr}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
        let write_stream = stream
            .try_clone()
            .map_err(|e| format!("valkey clone stream: {e}"))?;
        Ok(Self {
            reader: BufReader::with_capacity(IO_BUF_CAP, stream),
            writer: BufWriter::with_capacity(IO_BUF_CAP, write_stream),
            line_buf: Vec::with_capacity(256),
            bulk_buf: Vec::with_capacity(8192),
        })
    }

    #[inline]
    fn write_usize_ascii(&mut self, mut n: usize) -> Result<(), String> {
        let mut buf = [0u8; 20];
        let mut i = buf.len();
        if n == 0 {
            i -= 1;
            buf[i] = b'0';
        } else {
            while n > 0 {
                i -= 1;
                buf[i] = b'0' + (n % 10) as u8;
                n /= 10;
            }
        }
        self.writer
            .write_all(&buf[i..])
            .map_err(|e| format!("resp write: {e}"))
    }

    #[inline]
    fn write_bulk_arg(&mut self, arg: &[u8]) -> Result<(), String> {
        self.writer
            .write_all(b"$")
            .map_err(|e| format!("resp write: {e}"))?;
        self.write_usize_ascii(arg.len())?;
        self.writer
            .write_all(b"\r\n")
            .map_err(|e| format!("resp write: {e}"))?;
        self.writer
            .write_all(arg)
            .map_err(|e| format!("resp write: {e}"))?;
        self.writer
            .write_all(b"\r\n")
            .map_err(|e| format!("resp write: {e}"))
    }

    #[inline]
    fn write_array_hdr(&mut self, count: usize) -> Result<(), String> {
        self.writer
            .write_all(b"*")
            .map_err(|e| format!("resp write: {e}"))?;
        self.write_usize_ascii(count)?;
        self.writer
            .write_all(b"\r\n")
            .map_err(|e| format!("resp write: {e}"))
    }

    fn write_cmd(&mut self, args: &[&[u8]]) -> Result<(), String> {
        self.write_array_hdr(args.len())?;
        for &arg in args {
            self.write_bulk_arg(arg)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        self.writer.flush().map_err(|e| format!("resp flush: {e}"))
    }

    fn read_crlf_line(&mut self) -> Result<&[u8], String> {
        self.line_buf.clear();
        let n = self
            .reader
            .read_until(b'\n', &mut self.line_buf)
            .map_err(|e| format!("resp read line: {e}"))?;
        if n < 2 || self.line_buf[n - 2] != b'\r' || self.line_buf[n - 1] != b'\n' {
            return Err(format!("resp malformed line: {:?}", self.line_buf));
        }
        Ok(&self.line_buf[..n - 2])
    }

    fn read_simple_ok_or_pong(&mut self, expected: &[u8]) -> Result<(), String> {
        let line = self.read_crlf_line()?;
        if line.first() == Some(&b'+') && &line[1..] == expected {
            Ok(())
        } else {
            Err(format!(
                "resp expected +{}, got {:?}",
                String::from_utf8_lossy(expected),
                String::from_utf8_lossy(line)
            ))
        }
    }

    fn read_int(&mut self) -> Result<i64, String> {
        let line = self.read_crlf_line()?;
        if line.first() != Some(&b':') {
            return Err(format!(
                "resp expected integer, got {:?}",
                String::from_utf8_lossy(line)
            ));
        }
        let s = std::str::from_utf8(&line[1..]).map_err(|e| format!("resp int utf8: {e}"))?;
        s.parse::<i64>().map_err(|e| format!("resp int parse: {e}"))
    }

    fn read_bulk_into_scratch(&mut self) -> Result<Option<usize>, String> {
        let line = self.read_crlf_line()?;
        if line.first() != Some(&b'$') {
            return Err(format!(
                "resp expected bulk string, got {:?}",
                String::from_utf8_lossy(line)
            ));
        }
        let len_str =
            std::str::from_utf8(&line[1..]).map_err(|e| format!("resp bulk len utf8: {e}"))?;
        let len: isize = len_str
            .parse()
            .map_err(|e| format!("resp bulk len parse: {e}"))?;
        if len < 0 {
            return Ok(None);
        }
        let ulen = len as usize;
        self.bulk_buf.resize(ulen + 2, 0);
        self.reader
            .read_exact(&mut self.bulk_buf[..ulen + 2])
            .map_err(|e| format!("resp read bulk body: {e}"))?;
        if self.bulk_buf[ulen] != b'\r' || self.bulk_buf[ulen + 1] != b'\n' {
            return Err("resp bulk missing CRLF".into());
        }
        Ok(Some(ulen))
    }

    fn ping(&mut self) -> Result<(), String> {
        self.write_cmd(&[b"PING"])?;
        self.flush()?;
        self.read_simple_ok_or_pong(b"PONG")
    }

    fn send_set(&mut self, key: &[u8], val: &[u8]) -> Result<(), String> {
        self.write_cmd(&[b"SET", key, val])
    }

    fn set(&mut self, key: &[u8], val: &[u8]) -> Result<(), String> {
        self.send_set(key, val)?;
        self.flush()?;
        self.read_simple_ok_or_pong(b"OK")
    }

    fn send_get(&mut self, key: &[u8]) -> Result<(), String> {
        self.write_cmd(&[b"GET", key])
    }

    fn get_checked(&mut self, key: &[u8], expected_len: usize) -> Result<(), String> {
        self.send_get(key)?;
        self.flush()?;
        let got = self.read_bulk_into_scratch()?;
        if got != Some(expected_len) {
            return Err(format!(
                "valkey GET expected len {expected_len}, got {got:?}"
            ));
        }
        Ok(())
    }

    fn get_bytes(&mut self, key: &[u8]) -> Result<Option<&[u8]>, String> {
        self.send_get(key)?;
        self.flush()?;
        let Some(n) = self.read_bulk_into_scratch()? else {
            return Ok(None);
        };
        Ok(Some(&self.bulk_buf[..n]))
    }

    fn mset(&mut self, pairs: &[(&[u8], &[u8])]) -> Result<(), String> {
        self.write_array_hdr(1 + pairs.len() * 2)?;
        self.write_bulk_arg(b"MSET")?;
        for &(k, v) in pairs {
            self.write_bulk_arg(k)?;
            self.write_bulk_arg(v)?;
        }
        self.flush()?;
        self.read_simple_ok_or_pong(b"OK")
    }

    fn mget_checked(&mut self, keys: &[&[u8]], expected_val_len: usize) -> Result<(), String> {
        self.write_array_hdr(1 + keys.len())?;
        self.write_bulk_arg(b"MGET")?;
        for &k in keys {
            self.write_bulk_arg(k)?;
        }
        self.flush()?;
        let line = self.read_crlf_line()?;
        if line.first() != Some(&b'*') {
            return Err(format!(
                "resp MGET expected array, got {:?}",
                String::from_utf8_lossy(line)
            ));
        }
        let n: usize = std::str::from_utf8(&line[1..])
            .map_err(|e| format!("mget count utf8: {e}"))?
            .parse()
            .map_err(|e| format!("mget count parse: {e}"))?;
        if n != keys.len() {
            return Err(format!("mget expected {} items, got {n}", keys.len()));
        }
        for _ in 0..n {
            let got = self.read_bulk_into_scratch()?;
            if got != Some(expected_val_len) {
                return Err(format!(
                    "mget item expected len {expected_val_len}, got {got:?}"
                ));
            }
        }
        Ok(())
    }

    fn send_incrby(&mut self, key: &[u8], delta_ascii: &[u8]) -> Result<(), String> {
        self.write_cmd(&[b"INCRBY", key, delta_ascii])
    }

    fn incrby(&mut self, key: &[u8], delta_ascii: &[u8]) -> Result<i64, String> {
        self.send_incrby(key, delta_ascii)?;
        self.flush()?;
        self.read_int()
    }

    fn eval_int(&mut self, script: &[u8], keys: &[&[u8]], args: &[&[u8]]) -> Result<i64, String> {
        let numkeys_str = keys.len().to_string();
        self.write_array_hdr(3 + keys.len() + args.len())?;
        self.write_bulk_arg(b"EVAL")?;
        self.write_bulk_arg(script)?;
        self.write_bulk_arg(numkeys_str.as_bytes())?;
        for &k in keys {
            self.write_bulk_arg(k)?;
        }
        for &a in args {
            self.write_bulk_arg(a)?;
        }
        self.flush()?;
        self.read_int()
    }

    fn set_nx_px(&mut self, key: &[u8], token: &[u8], ttl_ms_ascii: &[u8]) -> Result<bool, String> {
        self.write_cmd(&[b"SET", key, token, b"NX", b"PX", ttl_ms_ascii])?;
        self.flush()?;
        let line = self.read_crlf_line()?;
        if line == b"+OK" {
            Ok(true)
        } else if line == b"$-1" {
            Ok(false)
        } else {
            Err(format!(
                "resp SET NX PX unexpected reply: {:?}",
                String::from_utf8_lossy(line)
            ))
        }
    }
}

// ============================================================================
// Zero-Clone Pipelined RVDT Framing Client (matching DataClient wire format)
// ============================================================================

struct RvdtPipeClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    next_stream_id: u64,
    req_buf: BinWriter,
    resp_buf: Vec<u8>,
}

impl RvdtPipeClient {
    fn connect(addr: SocketAddr) -> Result<Self, String> {
        let stream = TcpStream::connect(addr).map_err(|e| format!("rvdt connect {addr}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
        let write_stream = stream
            .try_clone()
            .map_err(|e| format!("rvdt clone stream: {e}"))?;
        Ok(Self {
            reader: BufReader::with_capacity(IO_BUF_CAP, stream),
            writer: BufWriter::with_capacity(IO_BUF_CAP, write_stream),
            next_stream_id: 1,
            req_buf: BinWriter::with_capacity(64 * 1024),
            resp_buf: Vec::with_capacity(64 * 1024),
        })
    }

    fn alloc_sid(&mut self) -> u64 {
        let sid = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
        sid
    }

    fn flush(&mut self) -> Result<(), String> {
        self.writer.flush().map_err(|e| format!("rvdt flush: {e}"))
    }

    fn send_dict_put_single(
        &mut self,
        object_id: u64,
        key: &[u8],
        val: &[u8],
        durable: bool,
    ) -> Result<(), String> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(1);
        self.req_buf.write_bytes(key);
        self.req_buf.write_bytes(val);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        let sid = self.alloc_sid();
        let hdr = FrameHeader::request(Opcode::DictPut, flags, sid, self.req_buf.len() as u32);
        write_frame(&mut self.writer, &hdr, self.req_buf.as_slice())
            .map_err(|e| format!("rvdt write dict_put: {e}"))
    }

    fn recv_dict_put(&mut self) -> Result<u64, String> {
        self.recv_ok_frame()?;
        let mut r = BinReader::new(&self.resp_buf);
        let ver = r
            .read_u64()
            .map_err(|e| format!("rvdt dict_put ver: {e}"))?;
        let written = r
            .read_u32()
            .map_err(|e| format!("rvdt dict_put written: {e}"))?;
        r.finish()
            .map_err(|e| format!("rvdt dict_put finish: {e}"))?;
        if written != 1 {
            return Err(format!("rvdt dict_put expected written=1, got {written}"));
        }
        Ok(ver)
    }

    fn send_dict_get_single(&mut self, object_id: u64, key: &[u8]) -> Result<(), String> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(1);
        self.req_buf.write_bytes(key);
        let sid = self.alloc_sid();
        let hdr = FrameHeader::request(Opcode::DictGet, 0, sid, self.req_buf.len() as u32);
        write_frame(&mut self.writer, &hdr, self.req_buf.as_slice())
            .map_err(|e| format!("rvdt write dict_get: {e}"))
    }

    fn recv_dict_get_checked(&mut self, expected_len: usize) -> Result<(), String> {
        self.recv_ok_frame()?;
        let mut r = BinReader::new(&self.resp_buf);
        let count = r
            .read_u32()
            .map_err(|e| format!("rvdt dict_get count: {e}"))?;
        if count != 1 {
            return Err(format!("rvdt dict_get expected count=1, got {count}"));
        }
        let present = r
            .read_bool_u8("present")
            .map_err(|e| format!("rvdt dict_get present: {e}"))?;
        if !present {
            return Err("rvdt dict_get missing key".into());
        }
        let _ver = r
            .read_u64()
            .map_err(|e| format!("rvdt dict_get ver: {e}"))?;
        let val = r
            .read_bytes_slice()
            .map_err(|e| format!("rvdt dict_get val: {e}"))?;
        if val.len() != expected_len {
            return Err(format!(
                "rvdt dict_get expected len {expected_len}, got {}",
                val.len()
            ));
        }
        r.finish().map_err(|e| format!("rvdt dict_get finish: {e}"))
    }

    fn send_counter_add(
        &mut self,
        object_id: u64,
        delta: i64,
        durable: bool,
    ) -> Result<(), String> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_i64(delta);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        let sid = self.alloc_sid();
        let hdr = FrameHeader::request(Opcode::CounterAdd, flags, sid, self.req_buf.len() as u32);
        write_frame(&mut self.writer, &hdr, self.req_buf.as_slice())
            .map_err(|e| format!("rvdt write counter_add: {e}"))
    }

    fn recv_counter_add(&mut self) -> Result<i64, String> {
        self.recv_ok_frame()?;
        let mut r = BinReader::new(&self.resp_buf);
        let val = r
            .read_i64()
            .map_err(|e| format!("rvdt counter_add val: {e}"))?;
        r.finish()
            .map_err(|e| format!("rvdt counter_add finish: {e}"))?;
        Ok(val)
    }

    fn recv_ok_frame(&mut self) -> Result<(), String> {
        let Some(raw) = read_raw_frame(&mut self.reader, &mut self.resp_buf)
            .map_err(|e| format!("rvdt read frame: {e}"))?
        else {
            return Err("rvdt server closed connection".into());
        };
        let hdr = raw
            .validate(true)
            .map_err(|e| format!("rvdt validate frame: {e}"))?;
        if hdr.status != StatusCode::Ok {
            let err = decode_error_payload(hdr.status, &self.resp_buf);
            return Err(format!("rvdt server error: {err}"));
        }
        Ok(())
    }
}

// ============================================================================
// Pure-std NATS Core + JetStream Client (for nats-server 2.10)
// ============================================================================

enum NatsFrame {
    Pong,
    Msg {
        reply_to: Option<String>,
        payload_len: usize,
    },
    HMsg {
        header_len: usize,
        total_len: usize,
    },
}

struct NatsClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    line_buf: String,
    payload_buf: Vec<u8>,
    next_sid: u64,
}

impl NatsClient {
    fn connect(addr: SocketAddr) -> Result<Self, String> {
        let stream = TcpStream::connect(addr).map_err(|e| format!("nats connect {addr}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
        let write_stream = stream
            .try_clone()
            .map_err(|e| format!("nats clone stream: {e}"))?;
        let mut client = Self {
            reader: BufReader::with_capacity(IO_BUF_CAP, stream),
            writer: BufWriter::with_capacity(IO_BUF_CAP, write_stream),
            line_buf: String::with_capacity(256),
            payload_buf: Vec::with_capacity(8192),
            next_sid: 1,
        };

        // Read initial INFO line.
        client.read_line_trimmed()?;
        if !client.line_buf.starts_with("INFO ") {
            return Err(format!(
                "nats expected INFO greeting, got {:?}",
                client.line_buf
            ));
        }

        client
            .writer
            .write_all(
                b"CONNECT {\"verbose\":false,\"pedantic\":false,\"headers\":true,\"no_responders\":true}\r\nPING\r\n",
            )
            .map_err(|e| format!("nats connect write: {e}"))?;
        client.flush()?;

        match client.read_frame()? {
            NatsFrame::Pong => Ok(client),
            _ => Err("nats expected PONG after CONNECT".into()),
        }
    }

    fn flush(&mut self) -> Result<(), String> {
        self.writer.flush().map_err(|e| format!("nats flush: {e}"))
    }

    fn read_line_trimmed(&mut self) -> Result<(), String> {
        self.line_buf.clear();
        let n = self
            .reader
            .read_line(&mut self.line_buf)
            .map_err(|e| format!("nats read line: {e}"))?;
        if n == 0 {
            return Err("nats unexpected EOF".into());
        }
        while self.line_buf.ends_with('\n') || self.line_buf.ends_with('\r') {
            self.line_buf.pop();
        }
        Ok(())
    }

    fn read_frame(&mut self) -> Result<NatsFrame, String> {
        loop {
            self.read_line_trimmed()?;
            if self.line_buf == "PING" {
                self.writer
                    .write_all(b"PONG\r\n")
                    .map_err(|e| format!("nats write PONG: {e}"))?;
                self.flush()?;
                continue;
            }
            if self.line_buf == "PONG" {
                return Ok(NatsFrame::Pong);
            }
            if self.line_buf == "+OK" || self.line_buf.starts_with("INFO ") {
                continue;
            }
            if self.line_buf.starts_with("-ERR") {
                return Err(format!("nats server error: {}", self.line_buf));
            }
            if self.line_buf.starts_with("MSG ") {
                // MSG <subject> <sid> [reply-to] <#bytes>
                let mut parts = self.line_buf.split_ascii_whitespace();
                let _cmd = parts.next();
                let _subj = parts.next();
                let _sid = parts.next();
                let fourth = parts.next().ok_or("nats malformed MSG (missing len)")?;
                let (reply_to, len_str) = match parts.next() {
                    Some(fifth) => (Some(fourth.to_owned()), fifth),
                    None => (None, fourth),
                };
                let payload_len: usize = len_str
                    .parse()
                    .map_err(|e| format!("nats MSG len parse `{len_str}`: {e}"))?;
                self.payload_buf.resize(payload_len + 2, 0);
                self.reader
                    .read_exact(&mut self.payload_buf[..payload_len + 2])
                    .map_err(|e| format!("nats read MSG payload: {e}"))?;
                return Ok(NatsFrame::Msg {
                    reply_to,
                    payload_len,
                });
            }
            if self.line_buf.starts_with("HMSG ") {
                // HMSG <subject> <sid> [reply-to] <#header-bytes> <#total-bytes>
                let parts: Vec<&str> = self.line_buf.split_ascii_whitespace().collect();
                if parts.len() != 5 && parts.len() != 6 {
                    return Err(format!("nats malformed HMSG: {}", self.line_buf));
                }
                let header_len: usize = parts[parts.len() - 2]
                    .parse()
                    .map_err(|e| format!("nats HMSG hdr len: {e}"))?;
                let total_len: usize = parts[parts.len() - 1]
                    .parse()
                    .map_err(|e| format!("nats HMSG total len: {e}"))?;
                self.payload_buf.resize(total_len + 2, 0);
                self.reader
                    .read_exact(&mut self.payload_buf[..total_len + 2])
                    .map_err(|e| format!("nats read HMSG payload: {e}"))?;
                return Ok(NatsFrame::HMsg {
                    header_len,
                    total_len,
                });
            }
            return Err(format!("nats unexpected frame line: {:?}", self.line_buf));
        }
    }

    fn payload(&self, len: usize) -> &[u8] {
        &self.payload_buf[..len]
    }

    fn ping_pong(&mut self) -> Result<(), String> {
        self.writer
            .write_all(b"PING\r\n")
            .map_err(|e| format!("nats write PING: {e}"))?;
        self.flush()?;
        match self.read_frame()? {
            NatsFrame::Pong => Ok(()),
            _ => Err("nats expected PONG".into()),
        }
    }

    fn sub(&mut self, subject: &str) -> Result<u64, String> {
        let sid = self.next_sid;
        self.next_sid += 1;
        write!(self.writer, "SUB {subject} {sid}\r\n")
            .map_err(|e| format!("nats write SUB: {e}"))?;
        Ok(sid)
    }

    fn unsub(&mut self, sid: u64) -> Result<(), String> {
        write!(self.writer, "UNSUB {sid}\r\n").map_err(|e| format!("nats write UNSUB: {e}"))
    }

    #[inline]
    fn write_pub_raw(
        &mut self,
        subject: &str,
        reply_to: Option<&str>,
        payload: &[u8],
    ) -> Result<(), String> {
        match reply_to {
            Some(r) => write!(self.writer, "PUB {subject} {r} {}\r\n", payload.len()),
            None => write!(self.writer, "PUB {subject} {}\r\n", payload.len()),
        }
        .map_err(|e| format!("nats write PUB hdr: {e}"))?;
        self.writer
            .write_all(payload)
            .map_err(|e| format!("nats write PUB body: {e}"))?;
        self.writer
            .write_all(b"\r\n")
            .map_err(|e| format!("nats write PUB crlf: {e}"))
    }

    fn js_request(&mut self, subject: &str, body: &[u8]) -> Result<String, String> {
        let inbox = format!("_INBOX.ctl.{}", self.next_sid);
        let sid = self.sub(&inbox)?;
        self.write_pub_raw(subject, Some(&inbox), body)?;
        self.flush()?;
        let resp = match self.read_frame()? {
            NatsFrame::Msg { payload_len, .. } => {
                String::from_utf8_lossy(self.payload(payload_len)).into_owned()
            }
            NatsFrame::HMsg {
                header_len,
                total_len,
            } => {
                let hdr = String::from_utf8_lossy(&self.payload_buf[..header_len]);
                return Err(format!(
                    "nats JS request `{subject}` got HMSG (total={total_len}): {hdr}"
                ));
            }
            NatsFrame::Pong => {
                return Err(format!("nats JS request `{subject}` got unexpected PONG"));
            }
        };
        self.unsub(sid)?;
        self.flush()?;
        if resp.contains("\"error\"") {
            return Err(format!("nats JS API error on `{subject}`: {resp}"));
        }
        Ok(resp)
    }

    fn js_info_ready(&mut self) -> Result<(), String> {
        let _ = self.js_request("$JS.API.INFO", b"")?;
        Ok(())
    }

    fn js_create_stream(
        &mut self,
        name: &str,
        subject: &str,
        storage: &str,
        retention: &str,
        max_msgs: usize,
    ) -> Result<(), String> {
        let body = format!(
            "{{\"name\":\"{name}\",\"subjects\":[\"{subject}\"],\"storage\":\"{storage}\",\"retention\":\"{retention}\",\"max_msgs\":{max_msgs}}}"
        );
        let subj = format!("$JS.API.STREAM.CREATE.{name}");
        let _ = self.js_request(&subj, body.as_bytes())?;
        Ok(())
    }

    fn js_delete_stream(&mut self, name: &str) -> Result<(), String> {
        let subj = format!("$JS.API.STREAM.DELETE.{name}");
        let _ = self.js_request(&subj, b"")?;
        Ok(())
    }

    fn js_create_pull_consumer(
        &mut self,
        stream: &str,
        durable: &str,
        ack_policy: &str,
        max_ack_pending: usize,
    ) -> Result<(), String> {
        let body = format!(
            "{{\"stream_name\":\"{stream}\",\"durable_name\":\"{durable}\",\"config\":{{\"durable_name\":\"{durable}\",\"ack_policy\":\"{ack_policy}\",\"deliver_policy\":\"all\",\"ack_wait\":30000000000,\"max_ack_pending\":{max_ack_pending}}}}}"
        );
        let subj = format!("$JS.API.CONSUMER.CREATE.{stream}.{durable}");
        let _ = self.js_request(&subj, body.as_bytes())?;
        Ok(())
    }

    fn js_publish_batch(
        &mut self,
        subject: &str,
        ack_inbox: &str,
        payload: &[u8],
        batch: usize,
    ) -> Result<(), String> {
        for _ in 0..batch {
            self.write_pub_raw(subject, Some(ack_inbox), payload)?;
        }
        self.flush()?;
        for _ in 0..batch {
            match self.read_frame()? {
                NatsFrame::Msg { payload_len, .. } => {
                    let body = self.payload(payload_len);
                    if body.windows(7).any(|w| w == b"\"error\"") {
                        return Err(format!(
                            "nats JS publish ack error: {}",
                            String::from_utf8_lossy(body)
                        ));
                    }
                }
                NatsFrame::HMsg { header_len, .. } => {
                    let hdr = String::from_utf8_lossy(&self.payload_buf[..header_len]);
                    return Err(format!("nats JS publish unexpected HMSG: {hdr}"));
                }
                NatsFrame::Pong => return Err("nats JS publish unexpected PONG".into()),
            }
        }
        Ok(())
    }

    fn js_pull_batch(
        &mut self,
        next_subject: &str,
        fetch_inbox: &str,
        req_json: &[u8],
        batch: usize,
        expected_payload_len: usize,
        ack_replies: Option<&mut Vec<String>>,
    ) -> Result<(), String> {
        self.write_pub_raw(next_subject, Some(fetch_inbox), req_json)?;
        self.flush()?;

        if let Some(replies) = ack_replies {
            replies.clear();
            for _ in 0..batch {
                match self.read_frame()? {
                    NatsFrame::Msg {
                        reply_to,
                        payload_len,
                    } => {
                        if payload_len != expected_payload_len {
                            return Err(format!(
                                "nats JS pull payload len mismatch: expected {expected_payload_len}, got {payload_len}"
                            ));
                        }
                        let r = reply_to.ok_or("nats JS pull missing ack reply subject")?;
                        replies.push(r);
                    }
                    NatsFrame::HMsg { header_len, .. } => {
                        let hdr = String::from_utf8_lossy(&self.payload_buf[..header_len]);
                        return Err(format!("nats JS pull got HMSG: {hdr}"));
                    }
                    NatsFrame::Pong => return Err("nats JS pull got unexpected PONG".into()),
                }
            }
            for r in replies.iter() {
                self.write_pub_raw(r, None, b"+ACK")?;
            }
            self.writer
                .write_all(b"PING\r\n")
                .map_err(|e| format!("nats write ack PING: {e}"))?;
            self.flush()?;
            match self.read_frame()? {
                NatsFrame::Pong => Ok(()),
                _ => Err("nats expected PONG after batch +ACK".into()),
            }
        } else {
            for _ in 0..batch {
                match self.read_frame()? {
                    NatsFrame::Msg { payload_len, .. } => {
                        if payload_len != expected_payload_len {
                            return Err(format!(
                                "nats JS pull payload len mismatch: expected {expected_payload_len}, got {payload_len}"
                            ));
                        }
                    }
                    NatsFrame::HMsg { header_len, .. } => {
                        let hdr = String::from_utf8_lossy(&self.payload_buf[..header_len]);
                        return Err(format!("nats JS pull got HMSG: {hdr}"));
                    }
                    NatsFrame::Pong => return Err("nats JS pull got unexpected PONG".into()),
                }
            }
            Ok(())
        }
    }
}

// ============================================================================
// Latency & Throughput Reporting Utilities
// ============================================================================

#[derive(Copy, Clone, Debug)]
struct BenchResult {
    rate: f64,
    p50_us: f64,
    p99_us: f64,
}

fn summarize_latencies(
    total_units: usize,
    elapsed: Duration,
    mut lats_ns: Vec<u64>,
) -> BenchResult {
    lats_ns.sort_unstable();
    let (p50_us, p99_us) = if lats_ns.is_empty() {
        (0.0, 0.0)
    } else {
        let p50_idx = (lats_ns.len() - 1) * 50 / 100;
        let p99_idx = (lats_ns.len() - 1) * 99 / 100;
        (
            lats_ns[p50_idx] as f64 / 1_000.0,
            lats_ns[p99_idx] as f64 / 1_000.0,
        )
    };
    let rate = total_units as f64 / elapsed.as_secs_f64();
    BenchResult {
        rate,
        p50_us,
        p99_us,
    }
}

fn print_kv_row(label: &str, unit: &str, res: BenchResult, lat_label: &str) {
    println!(
        "  {label:<58} {:>11.0} {unit:<8}  {lat_label} p50={:>7.1}us  p99={:>8.1}us",
        res.rate, res.p50_us, res.p99_us
    );
}

fn print_msg_row(label: &str, res: BenchResult, payload_bytes: usize, lat_label: &str) {
    let mib_s = res.rate * (payload_bytes as f64) / (1024.0 * 1024.0);
    println!(
        "  {label:<58} {:>11.0} msgs/s ({:>7.1} MiB/s)  {lat_label} p50={:>7.1}us  p99={:>8.1}us",
        res.rate, mib_s, res.p50_us, res.p99_us
    );
}

fn make_keys(prefix: &str, count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|i| format!("{prefix}:{i:04}").into_bytes())
        .collect()
}

fn connect_rvisor(addr: SocketAddr) -> DataClient {
    let c = DataClient::connect_tcp(addr).expect("connect rvisor DataClient");
    c.set_timeouts(Some(SOCKET_TIMEOUT), Some(SOCKET_TIMEOUT))
        .expect("set rvisor timeouts");
    c
}

/// Run a multi-connection benchmark where all `conns` threads connect, warm up, sync on a barrier,
/// execute the timed workload, and merge per-thread latency samples.
fn run_concurrent<F>(conns: usize, total_units: usize, worker_fn: F) -> BenchResult
where
    F: Fn(usize, &Barrier, &Barrier) -> Vec<u64> + Send + Sync,
{
    let start_barrier = Barrier::new(conns + 1);
    let end_barrier = Barrier::new(conns + 1);
    let (elapsed, all_lats) = thread::scope(|s| {
        let mut handles = Vec::with_capacity(conns);
        for tid in 0..conns {
            let wf = &worker_fn;
            let sb = &start_barrier;
            let eb = &end_barrier;
            handles.push(s.spawn(move || wf(tid, sb, eb)));
        }
        start_barrier.wait();
        let t0 = Instant::now();
        end_barrier.wait();
        let elapsed = t0.elapsed();

        let mut merged = Vec::new();
        for h in handles {
            merged.extend(h.join().expect("worker thread panicked"));
        }
        (elapsed, merged)
    });
    summarize_latencies(total_units, elapsed, all_lats)
}

// ============================================================================
// Benchmark 1: Dict vs Valkey 7.2
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn bench_rvisor_dict_single(
    addr: SocketAddr,
    dict_id: u64,
    conns: usize,
    pipeline: usize,
    val_size: usize,
    durable: bool,
    is_get: bool,
    waves_per_conn: usize,
    warmup_waves: usize,
) -> BenchResult {
    let total_ops = conns * waves_per_conn * pipeline;
    run_concurrent(conns, total_ops, |tid, sb, eb| {
        let keys = make_keys(&format!("dk-{val_size}-{tid}"), 256);
        let val = vec![0x5Au8; val_size];
        if pipeline == 1 {
            let mut c = connect_rvisor(addr);
            if is_get {
                let pairs: Vec<(&[u8], &[u8])> = keys
                    .iter()
                    .map(|k| (k.as_slice(), val.as_slice()))
                    .collect();
                c.dict_put(dict_id, &pairs, false)
                    .expect("prepopulate rvisor dict");
            }
            for i in 0..warmup_waves {
                let k = &keys[i & 255];
                if is_get {
                    let res = c
                        .dict_get(dict_id, &[k.as_slice()], false)
                        .expect("warmup get");
                    assert_eq!(res[0].as_ref().expect("hit").value.len(), val_size);
                } else {
                    c.dict_put(dict_id, &[(k.as_slice(), val.as_slice())], durable)
                        .expect("warmup put");
                }
            }
            let mut lats = Vec::with_capacity(waves_per_conn);
            sb.wait();
            for i in 0..waves_per_conn {
                let k = &keys[i & 255];
                let t = Instant::now();
                if is_get {
                    let res = c
                        .dict_get(dict_id, &[k.as_slice()], false)
                        .expect("dict get");
                    assert_eq!(res[0].as_ref().expect("hit").value.len(), val_size);
                } else {
                    c.dict_put(dict_id, &[(k.as_slice(), val.as_slice())], durable)
                        .expect("dict put");
                }
                lats.push(t.elapsed().as_nanos() as u64);
            }
            eb.wait();
            lats
        } else {
            if is_get {
                let mut prep = connect_rvisor(addr);
                let pairs: Vec<(&[u8], &[u8])> = keys
                    .iter()
                    .map(|k| (k.as_slice(), val.as_slice()))
                    .collect();
                prep.dict_put(dict_id, &pairs, false)
                    .expect("prepopulate rvisor dict");
            }
            let mut c = RvdtPipeClient::connect(addr).expect("connect rvdt pipe");
            for w in 0..warmup_waves {
                for p in 0..pipeline {
                    let k = &keys[(w * pipeline + p) & 255];
                    if is_get {
                        c.send_dict_get_single(dict_id, k).expect("send get");
                    } else {
                        c.send_dict_put_single(dict_id, k, &val, durable)
                            .expect("send put");
                    }
                }
                c.flush().expect("flush");
                for _ in 0..pipeline {
                    if is_get {
                        c.recv_dict_get_checked(val_size).expect("recv get");
                    } else {
                        c.recv_dict_put().expect("recv put");
                    }
                }
            }
            let mut lats = Vec::with_capacity(waves_per_conn);
            sb.wait();
            for w in 0..waves_per_conn {
                let t = Instant::now();
                for p in 0..pipeline {
                    let k = &keys[(w * pipeline + p) & 255];
                    if is_get {
                        c.send_dict_get_single(dict_id, k).expect("send get");
                    } else {
                        c.send_dict_put_single(dict_id, k, &val, durable)
                            .expect("send put");
                    }
                }
                c.flush().expect("flush");
                for _ in 0..pipeline {
                    if is_get {
                        c.recv_dict_get_checked(val_size).expect("recv get");
                    } else {
                        c.recv_dict_put().expect("recv put");
                    }
                }
                lats.push(t.elapsed().as_nanos() as u64);
            }
            eb.wait();
            lats
        }
    })
}

fn bench_valkey_single(
    addr: SocketAddr,
    conns: usize,
    pipeline: usize,
    val_size: usize,
    is_get: bool,
    waves_per_conn: usize,
    warmup_waves: usize,
) -> BenchResult {
    let total_ops = conns * waves_per_conn * pipeline;
    run_concurrent(conns, total_ops, |tid, sb, eb| {
        let keys = make_keys(&format!("vk-{val_size}-{tid}"), 256);
        let val = vec![0x5Au8; val_size];
        let mut c = RespClient::connect(addr).expect("connect valkey");
        if is_get {
            let pairs: Vec<(&[u8], &[u8])> = keys
                .iter()
                .map(|k| (k.as_slice(), val.as_slice()))
                .collect();
            c.mset(&pairs).expect("prepopulate valkey");
        }

        if pipeline == 1 {
            for i in 0..warmup_waves {
                let k = &keys[i & 255];
                if is_get {
                    c.get_checked(k, val_size).expect("warmup valkey get");
                } else {
                    c.set(k, &val).expect("warmup valkey set");
                }
            }
            let mut lats = Vec::with_capacity(waves_per_conn);
            sb.wait();
            for i in 0..waves_per_conn {
                let k = &keys[i & 255];
                let t = Instant::now();
                if is_get {
                    c.get_checked(k, val_size).expect("valkey get");
                } else {
                    c.set(k, &val).expect("valkey set");
                }
                lats.push(t.elapsed().as_nanos() as u64);
            }
            eb.wait();
            lats
        } else {
            for w in 0..warmup_waves {
                for p in 0..pipeline {
                    let k = &keys[(w * pipeline + p) & 255];
                    if is_get {
                        c.send_get(k).expect("send valkey get");
                    } else {
                        c.send_set(k, &val).expect("send valkey set");
                    }
                }
                c.flush().expect("flush valkey");
                for _ in 0..pipeline {
                    if is_get {
                        assert_eq!(
                            c.read_bulk_into_scratch().expect("read bulk"),
                            Some(val_size)
                        );
                    } else {
                        c.read_simple_ok_or_pong(b"OK").expect("read OK");
                    }
                }
            }
            let mut lats = Vec::with_capacity(waves_per_conn);
            sb.wait();
            for w in 0..waves_per_conn {
                let t = Instant::now();
                for p in 0..pipeline {
                    let k = &keys[(w * pipeline + p) & 255];
                    if is_get {
                        c.send_get(k).expect("send valkey get");
                    } else {
                        c.send_set(k, &val).expect("send valkey set");
                    }
                }
                c.flush().expect("flush valkey");
                for _ in 0..pipeline {
                    if is_get {
                        assert_eq!(
                            c.read_bulk_into_scratch().expect("read bulk"),
                            Some(val_size)
                        );
                    } else {
                        c.read_simple_ok_or_pong(b"OK").expect("read OK");
                    }
                }
                lats.push(t.elapsed().as_nanos() as u64);
            }
            eb.wait();
            lats
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn bench_rvisor_dict_batch(
    addr: SocketAddr,
    dict_id: u64,
    conns: usize,
    batch: usize,
    val_size: usize,
    durable: bool,
    is_get: bool,
    batches_per_conn: usize,
    warmup_batches: usize,
) -> BenchResult {
    let total_keys = conns * batches_per_conn * batch;
    run_concurrent(conns, total_keys, |tid, sb, eb| {
        let keys = make_keys(&format!("db-{val_size}-{tid}"), batch);
        let val = vec![0x33u8; val_size];
        let key_refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
        let pairs: Vec<(&[u8], &[u8])> = keys
            .iter()
            .map(|k| (k.as_slice(), val.as_slice()))
            .collect();

        let mut c = connect_rvisor(addr);
        if is_get {
            c.dict_put(dict_id, &pairs, false)
                .expect("prepopulate batch");
        }
        for _ in 0..warmup_batches {
            if is_get {
                let res = c.dict_get(dict_id, &key_refs, false).expect("warmup mget");
                assert_eq!(res.len(), batch);
            } else {
                c.dict_put(dict_id, &pairs, durable).expect("warmup mset");
            }
        }
        let mut lats = Vec::with_capacity(batches_per_conn);
        sb.wait();
        for _ in 0..batches_per_conn {
            let t = Instant::now();
            if is_get {
                let res = c
                    .dict_get(dict_id, &key_refs, false)
                    .expect("dict batch get");
                assert_eq!(res.len(), batch);
                assert_eq!(res[0].as_ref().expect("hit").value.len(), val_size);
            } else {
                c.dict_put(dict_id, &pairs, durable)
                    .expect("dict batch put");
            }
            lats.push(t.elapsed().as_nanos() as u64);
        }
        eb.wait();
        lats
    })
}

fn bench_valkey_mset_mget(
    addr: SocketAddr,
    conns: usize,
    batch: usize,
    val_size: usize,
    is_get: bool,
    batches_per_conn: usize,
    warmup_batches: usize,
) -> BenchResult {
    let total_keys = conns * batches_per_conn * batch;
    run_concurrent(conns, total_keys, |tid, sb, eb| {
        let keys = make_keys(&format!("vb-{val_size}-{tid}"), batch);
        let val = vec![0x33u8; val_size];
        let key_refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
        let pairs: Vec<(&[u8], &[u8])> = keys
            .iter()
            .map(|k| (k.as_slice(), val.as_slice()))
            .collect();

        let mut c = RespClient::connect(addr).expect("connect valkey");
        if is_get {
            c.mset(&pairs).expect("prepopulate valkey mset");
        }
        for _ in 0..warmup_batches {
            if is_get {
                c.mget_checked(&key_refs, val_size).expect("warmup mget");
            } else {
                c.mset(&pairs).expect("warmup mset");
            }
        }
        let mut lats = Vec::with_capacity(batches_per_conn);
        sb.wait();
        for _ in 0..batches_per_conn {
            let t = Instant::now();
            if is_get {
                c.mget_checked(&key_refs, val_size).expect("valkey mget");
            } else {
                c.mset(&pairs).expect("valkey mset");
            }
            lats.push(t.elapsed().as_nanos() as u64);
        }
        eb.wait();
        lats
    })
}

#[test]
#[ignore = "benchmark: requires valkey-server"]
fn bench_1_dict_vs_valkey() {
    let Some(valkey_bin) = find_binary("valkey-server", VALKEY_FALLBACKS) else {
        println!(
            "SKIP bench_1_dict_vs_valkey: comparator binary `valkey-server` not found in PATH or {VALKEY_FALLBACKS:?}"
        );
        return;
    };

    let rv_mem = RvisorServerGuard::spawn("dict-mem", RvisorMode::Memory);
    let rv_buf = RvisorServerGuard::spawn("dict-buf", RvisorMode::Buffered);
    let rv_fsync = RvisorServerGuard::spawn("dict-fsync", RvisorMode::Fdatasync);
    let vk_mem = ValkeyServerGuard::spawn(&valkey_bin, "dict-mem", ValkeyMode::Memory);
    let vk_aof = ValkeyServerGuard::spawn(&valkey_bin, "dict-aof", ValkeyMode::AofAlways);

    let dict_mem_id = connect_rvisor(rv_mem.addr())
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d-mem"))
        .expect("create d-mem")
        .object_id;
    let dict_buf_id = connect_rvisor(rv_buf.addr())
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d-buf"))
        .expect("create d-buf")
        .object_id;
    let dict_fsync_id = connect_rvisor(rv_fsync.addr())
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "bench",
            "d-fsync",
        ))
        .expect("create d-fsync")
        .object_id;

    println!("\n=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===");

    // 1A. Single-key SET & GET (64 B and 1 KiB, durable=false vs appendonly no)
    for &val_size in &[64usize, 1024usize] {
        println!(
            "\n--- [1A] Single-key SET/GET ({val_size}B, durable=false vs Valkey appendonly=no) ---"
        );
        let configs: &[(usize, usize, usize, usize, &str)] = &[
            (1, 1, 5_000, 500, "op"),
            (1, 64, 640, 64, "wave"),
            (16, 1, 2_000, 200, "op"),
            (16, 16, 250, 25, "wave"),
        ];
        for &(conns, pipe, waves, warmup, lat_lbl) in configs {
            let rv_set = bench_rvisor_dict_single(
                rv_mem.addr(),
                dict_mem_id,
                conns,
                pipe,
                val_size,
                false,
                false,
                waves,
                warmup,
            );
            let vk_set =
                bench_valkey_single(vk_mem.addr(), conns, pipe, val_size, false, waves, warmup);
            print_kv_row(
                &format!("rvisor DictPut  ({val_size}B, {conns}c, P={pipe}, mem)"),
                "ops/s",
                rv_set,
                lat_lbl,
            );
            print_kv_row(
                &format!("valkey SET      ({val_size}B, {conns}c, P={pipe}, mem)"),
                "ops/s",
                vk_set,
                lat_lbl,
            );

            let rv_get = bench_rvisor_dict_single(
                rv_mem.addr(),
                dict_mem_id,
                conns,
                pipe,
                val_size,
                false,
                true,
                waves,
                warmup,
            );
            let vk_get =
                bench_valkey_single(vk_mem.addr(), conns, pipe, val_size, true, waves, warmup);
            print_kv_row(
                &format!("rvisor DictGet  ({val_size}B, {conns}c, P={pipe}, mem)"),
                "ops/s",
                rv_get,
                lat_lbl,
            );
            print_kv_row(
                &format!("valkey GET      ({val_size}B, {conns}c, P={pipe}, mem)"),
                "ops/s",
                vk_get,
                lat_lbl,
            );
        }
    }

    // 1B. Batch DictPut/DictGet (batch=64) vs Valkey MSET/MGET (batch=64)
    println!(
        "\n--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---"
    );
    for &val_size in &[64usize, 1024usize] {
        for &(conns, batches, warmup) in
            &[(1usize, 500usize, 50usize), (16usize, 200usize, 20usize)]
        {
            let rv_put = bench_rvisor_dict_batch(
                rv_mem.addr(),
                dict_mem_id,
                conns,
                64,
                val_size,
                false,
                false,
                batches,
                warmup,
            );
            let vk_mset =
                bench_valkey_mset_mget(vk_mem.addr(), conns, 64, val_size, false, batches, warmup);
            print_kv_row(
                &format!("rvisor DictPut  ({val_size}B, {conns}c, B=64, mem)"),
                "keys/s",
                rv_put,
                "batch",
            );
            print_kv_row(
                &format!("valkey MSET     ({val_size}B, {conns}c, B=64, mem)"),
                "keys/s",
                vk_mset,
                "batch",
            );

            let rv_get = bench_rvisor_dict_batch(
                rv_mem.addr(),
                dict_mem_id,
                conns,
                64,
                val_size,
                false,
                true,
                batches,
                warmup,
            );
            let vk_mget =
                bench_valkey_mset_mget(vk_mem.addr(), conns, 64, val_size, true, batches, warmup);
            print_kv_row(
                &format!("rvisor DictGet  ({val_size}B, {conns}c, B=64, mem)"),
                "keys/s",
                rv_get,
                "batch",
            );
            print_kv_row(
                &format!("valkey MGET     ({val_size}B, {conns}c, B=64, mem)"),
                "keys/s",
                vk_mget,
                "batch",
            );
        }
    }

    // 1C. Durability comparison: memory vs WAL buffered vs WAL fdatasync vs Valkey appendfsync always
    println!("\n--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---");
    for &(conns, mem_ops, mem_warm, sync_ops, sync_warm) in &[
        (1usize, 5_000usize, 500usize, 100usize, 10usize),
        (16usize, 2_000usize, 200usize, 60usize, 10usize),
    ] {
        let r_mem = bench_rvisor_dict_single(
            rv_mem.addr(),
            dict_mem_id,
            conns,
            1,
            64,
            false,
            false,
            mem_ops,
            mem_warm,
        );
        let r_buf = bench_rvisor_dict_single(
            rv_buf.addr(),
            dict_buf_id,
            conns,
            1,
            64,
            true,
            false,
            mem_ops,
            mem_warm,
        );
        let r_fsync = bench_rvisor_dict_single(
            rv_fsync.addr(),
            dict_fsync_id,
            conns,
            1,
            64,
            true,
            false,
            sync_ops,
            sync_warm,
        );
        let v_mem = bench_valkey_single(vk_mem.addr(), conns, 1, 64, false, mem_ops, mem_warm);
        let v_aof = bench_valkey_single(vk_aof.addr(), conns, 1, 64, false, sync_ops, sync_warm);

        print_kv_row(
            &format!("rvisor DictPut  (64B, {conns}c, P=1, durable=false)"),
            "ops/s",
            r_mem,
            "op",
        );
        print_kv_row(
            &format!("rvisor DictPut  (64B, {conns}c, P=1, WAL buffered)"),
            "ops/s",
            r_buf,
            "op",
        );
        print_kv_row(
            &format!("rvisor DictPut  (64B, {conns}c, P=1, WAL fdatasync)"),
            "ops/s",
            r_fsync,
            "op",
        );
        print_kv_row(
            &format!("valkey SET      (64B, {conns}c, P=1, appendonly=no)"),
            "ops/s",
            v_mem,
            "op",
        );
        print_kv_row(
            &format!("valkey SET      (64B, {conns}c, P=1, appendfsync=always)"),
            "ops/s",
            v_aof,
            "op",
        );
    }

    let r_batch_fsync = bench_rvisor_dict_batch(
        rv_fsync.addr(),
        dict_fsync_id,
        16,
        64,
        64,
        true,
        false,
        40,
        5,
    );
    let v_batch_aof = bench_valkey_mset_mget(vk_aof.addr(), 16, 64, 64, false, 40, 5);
    print_kv_row(
        "rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)",
        "keys/s",
        r_batch_fsync,
        "batch",
    );
    print_kv_row(
        "valkey MSET     (64B, 16c, B=64, appendfsync=always)",
        "keys/s",
        v_batch_aof,
        "batch",
    );
}

// ============================================================================
// Benchmark 2: Counter vs Valkey 7.2
// ============================================================================

fn bench_rvisor_counter(
    addr: SocketAddr,
    counter_id: u64,
    conns: usize,
    pipeline: usize,
    durable: bool,
    waves_per_conn: usize,
    warmup_waves: usize,
) -> BenchResult {
    let total_ops = conns * waves_per_conn * pipeline;
    run_concurrent(conns, total_ops, |_tid, sb, eb| {
        if pipeline == 1 {
            let mut c = connect_rvisor(addr);
            for _ in 0..warmup_waves {
                c.counter_add(counter_id, 1, durable)
                    .expect("warmup counter_add");
            }
            let mut lats = Vec::with_capacity(waves_per_conn);
            sb.wait();
            for _ in 0..waves_per_conn {
                let t = Instant::now();
                let v = c.counter_add(counter_id, 1, durable).expect("counter_add");
                assert!(v > 0);
                lats.push(t.elapsed().as_nanos() as u64);
            }
            eb.wait();
            lats
        } else {
            let mut c = RvdtPipeClient::connect(addr).expect("connect rvdt pipe");
            for _ in 0..warmup_waves {
                for _ in 0..pipeline {
                    c.send_counter_add(counter_id, 1, durable)
                        .expect("send counter_add");
                }
                c.flush().expect("flush");
                for _ in 0..pipeline {
                    c.recv_counter_add().expect("recv counter_add");
                }
            }
            let mut lats = Vec::with_capacity(waves_per_conn);
            sb.wait();
            for _ in 0..waves_per_conn {
                let t = Instant::now();
                for _ in 0..pipeline {
                    c.send_counter_add(counter_id, 1, durable)
                        .expect("send counter_add");
                }
                c.flush().expect("flush");
                for _ in 0..pipeline {
                    let v = c.recv_counter_add().expect("recv counter_add");
                    assert!(v > 0);
                }
                lats.push(t.elapsed().as_nanos() as u64);
            }
            eb.wait();
            lats
        }
    })
}

fn bench_valkey_incrby(
    addr: SocketAddr,
    key: &[u8],
    conns: usize,
    pipeline: usize,
    waves_per_conn: usize,
    warmup_waves: usize,
) -> BenchResult {
    let total_ops = conns * waves_per_conn * pipeline;
    let key_owned = key.to_vec();
    run_concurrent(conns, total_ops, |_tid, sb, eb| {
        let mut c = RespClient::connect(addr).expect("connect valkey");
        if pipeline == 1 {
            for _ in 0..warmup_waves {
                c.incrby(&key_owned, b"1").expect("warmup incrby");
            }
            let mut lats = Vec::with_capacity(waves_per_conn);
            sb.wait();
            for _ in 0..waves_per_conn {
                let t = Instant::now();
                let v = c.incrby(&key_owned, b"1").expect("incrby");
                assert!(v > 0);
                lats.push(t.elapsed().as_nanos() as u64);
            }
            eb.wait();
            lats
        } else {
            for _ in 0..warmup_waves {
                for _ in 0..pipeline {
                    c.send_incrby(&key_owned, b"1").expect("send incrby");
                }
                c.flush().expect("flush");
                for _ in 0..pipeline {
                    c.read_int().expect("read int");
                }
            }
            let mut lats = Vec::with_capacity(waves_per_conn);
            sb.wait();
            for _ in 0..waves_per_conn {
                let t = Instant::now();
                for _ in 0..pipeline {
                    c.send_incrby(&key_owned, b"1").expect("send incrby");
                }
                c.flush().expect("flush");
                for _ in 0..pipeline {
                    let v = c.read_int().expect("read int");
                    assert!(v > 0);
                }
                lats.push(t.elapsed().as_nanos() as u64);
            }
            eb.wait();
            lats
        }
    })
}

fn bench_valkey_bounded_lua(
    addr: SocketAddr,
    key: &[u8],
    conns: usize,
    ops_per_conn: usize,
    warmup_ops: usize,
) -> BenchResult {
    let total_ops = conns * ops_per_conn;
    let key_owned = key.to_vec();
    run_concurrent(conns, total_ops, |_tid, sb, eb| {
        let mut c = RespClient::connect(addr).expect("connect valkey");
        let keys = [key_owned.as_slice()];
        let args = [&b"1"[..], &b"0"[..], &b"1000000"[..]];
        for _ in 0..warmup_ops {
            let v = c
                .eval_int(VALKEY_BOUNDED_INCR_LUA, &keys, &args)
                .expect("warmup bounded lua");
            assert!(v > 0 && v <= 1_000_000);
        }
        let mut lats = Vec::with_capacity(ops_per_conn);
        sb.wait();
        for _ in 0..ops_per_conn {
            let t = Instant::now();
            let v = c
                .eval_int(VALKEY_BOUNDED_INCR_LUA, &keys, &args)
                .expect("bounded lua");
            assert!(v > 0 && v <= 1_000_000);
            lats.push(t.elapsed().as_nanos() as u64);
        }
        eb.wait();
        lats
    })
}

#[test]
#[ignore = "benchmark: requires valkey-server"]
fn bench_2_counter_vs_valkey() {
    let Some(valkey_bin) = find_binary("valkey-server", VALKEY_FALLBACKS) else {
        println!(
            "SKIP bench_2_counter_vs_valkey: comparator binary `valkey-server` not found in PATH or {VALKEY_FALLBACKS:?}"
        );
        return;
    };

    let rv_mem = RvisorServerGuard::spawn("cnt-mem", RvisorMode::Memory);
    let rv_fsync = RvisorServerGuard::spawn("cnt-fsync", RvisorMode::Fdatasync);
    let vk_mem = ValkeyServerGuard::spawn(&valkey_bin, "cnt-mem", ValkeyMode::Memory);
    let vk_aof = ValkeyServerGuard::spawn(&valkey_bin, "cnt-aof", ValkeyMode::AofAlways);

    let cnt_mem_id = connect_rvisor(rv_mem.addr())
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "bench",
            "c-mem",
        ))
        .expect("create c-mem")
        .object_id;
    let cnt_fsync_id = connect_rvisor(rv_fsync.addr())
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "bench",
            "c-fsync",
        ))
        .expect("create c-fsync")
        .object_id;

    println!("\n=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===");

    println!("\n--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---");
    for &(conns, pipe, waves, warmup, lat_lbl) in &[
        (1usize, 1usize, 5_000usize, 500usize, "op"),
        (1, 64, 640, 64, "wave"),
        (16, 1, 2_000, 200, "op"),
        (16, 16, 250, 25, "wave"),
    ] {
        let rv = bench_rvisor_counter(rv_mem.addr(), cnt_mem_id, conns, pipe, false, waves, warmup);
        let vk = bench_valkey_incrby(vk_mem.addr(), b"cnt:mem", conns, pipe, waves, warmup);
        print_kv_row(
            &format!("rvisor CounterAdd ({conns}c, P={pipe}, mem)"),
            "ops/s",
            rv,
            lat_lbl,
        );
        print_kv_row(
            &format!("valkey INCRBY     ({conns}c, P={pipe}, mem)"),
            "ops/s",
            vk,
            lat_lbl,
        );
    }

    println!("\n--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---");
    for &(conns, pipe, waves, warmup, lat_lbl) in &[
        (1usize, 1usize, 100usize, 10usize, "op"),
        (16, 1, 60, 10, "op"),
        (16, 16, 8, 2, "wave"),
    ] {
        let rv = bench_rvisor_counter(
            rv_fsync.addr(),
            cnt_fsync_id,
            conns,
            pipe,
            true,
            waves,
            warmup,
        );
        let vk = bench_valkey_incrby(vk_aof.addr(), b"cnt:aof", conns, pipe, waves, warmup);
        print_kv_row(
            &format!("rvisor CounterAdd ({conns}c, P={pipe}, WAL fdatasync)"),
            "ops/s",
            rv,
            lat_lbl,
        );
        print_kv_row(
            &format!("valkey INCRBY     ({conns}c, P={pipe}, appendfsync=always)"),
            "ops/s",
            vk,
            lat_lbl,
        );
    }

    println!("\n--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---");
    for &(conns, ops, warmup, suffix) in &[
        (1usize, 5_000usize, 500usize, "1c"),
        (16usize, 2_000usize, 200usize, "16c"),
    ] {
        let mut req =
            CreateOrOpenReq::named(ObjectKind::Counter, "bench", format!("c-bounded-{suffix}"));
        req.consistency = Consistency::Global;
        req.min_val = Some(0);
        req.max_val = Some(1_000_000);
        let bounded_id = connect_rvisor(rv_mem.addr())
            .create_or_open(&req)
            .expect("create bounded counter")
            .object_id;

        let rv = bench_rvisor_counter(rv_mem.addr(), bounded_id, conns, 1, false, ops, warmup);
        let vk_key = format!("cnt:bounded:{suffix}");
        let vk = bench_valkey_bounded_lua(vk_mem.addr(), vk_key.as_bytes(), conns, ops, warmup);
        print_kv_row(
            &format!("rvisor BoundedCounter ({conns}c, P=1, mem)"),
            "ops/s",
            rv,
            "op",
        );
        print_kv_row(
            &format!("valkey Lua EVAL bound ({conns}c, P=1, mem)"),
            "ops/s",
            vk,
            "op",
        );
    }
}

// ============================================================================
// Benchmark 3: Lock (acquire + check + release) vs Valkey 7.2
// ============================================================================

fn bench_rvisor_lock_cycles(
    addr: SocketAddr,
    tag: &str,
    conns: usize,
    cycles_per_conn: usize,
    warmup_cycles: usize,
) -> BenchResult {
    // Pre-create disjoint lock objects (one per connection).
    let mut setup = connect_rvisor(addr);
    let lock_ids: Vec<u64> = (0..conns)
        .map(|tid| {
            setup
                .create_or_open(&CreateOrOpenReq::named(
                    ObjectKind::Lock,
                    "bench",
                    format!("lk-{tag}-{tid}"),
                ))
                .expect("create lock")
                .object_id
        })
        .collect();

    let total_cycles = conns * cycles_per_conn;
    run_concurrent(conns, total_cycles, |tid, sb, eb| {
        let mut c = connect_rvisor(addr);
        let lock_id = lock_ids[tid];
        let holder = format!("holder-{tid}");
        for _ in 0..warmup_cycles {
            let g = c
                .lock_acquire(lock_id, &holder, LockMode::Exclusive, 30_000, 0)
                .expect("warmup acq");
            let chk = c
                .lock_check(lock_id, &holder, g.fencing_token)
                .expect("warmup check");
            assert_eq!(chk.fencing_token, g.fencing_token);
            c.lock_release(lock_id, &holder, g.fencing_token)
                .expect("warmup rel");
        }
        let mut lats = Vec::with_capacity(cycles_per_conn);
        sb.wait();
        for _ in 0..cycles_per_conn {
            let t = Instant::now();
            let g = c
                .lock_acquire(lock_id, &holder, LockMode::Exclusive, 30_000, 0)
                .expect("lock acq");
            let chk = c
                .lock_check(lock_id, &holder, g.fencing_token)
                .expect("lock check");
            assert_eq!(chk.fencing_token, g.fencing_token);
            c.lock_release(lock_id, &holder, g.fencing_token)
                .expect("lock rel");
            lats.push(t.elapsed().as_nanos() as u64);
        }
        eb.wait();
        lats
    })
}

fn bench_valkey_lock_cycles(
    addr: SocketAddr,
    tag: &str,
    conns: usize,
    cycles_per_conn: usize,
    warmup_cycles: usize,
) -> BenchResult {
    let total_cycles = conns * cycles_per_conn;
    run_concurrent(conns, total_cycles, |tid, sb, eb| {
        let mut c = RespClient::connect(addr).expect("connect valkey");
        let key = format!("vlk:{tag}:{tid}").into_bytes();
        let mut seq = 0u64;
        for _ in 0..warmup_cycles {
            seq += 1;
            let tok = format!("t{tid}-{seq}");
            assert!(
                c.set_nx_px(&key, tok.as_bytes(), b"30000")
                    .expect("warmup set nx")
            );
            let got = c.get_bytes(&key).expect("warmup get");
            assert_eq!(got, Some(tok.as_bytes()));
            let del = c
                .eval_int(VALKEY_LOCK_RELEASE_LUA, &[&key], &[tok.as_bytes()])
                .expect("warmup release");
            assert_eq!(del, 1);
        }
        let mut lats = Vec::with_capacity(cycles_per_conn);
        sb.wait();
        for _ in 0..cycles_per_conn {
            seq += 1;
            let tok = format!("t{tid}-{seq}");
            let t = Instant::now();
            assert!(c.set_nx_px(&key, tok.as_bytes(), b"30000").expect("set nx"));
            let got = c.get_bytes(&key).expect("get check");
            assert_eq!(got, Some(tok.as_bytes()));
            let del = c
                .eval_int(VALKEY_LOCK_RELEASE_LUA, &[&key], &[tok.as_bytes()])
                .expect("lua release");
            assert_eq!(del, 1);
            lats.push(t.elapsed().as_nanos() as u64);
        }
        eb.wait();
        lats
    })
}

#[test]
#[ignore = "benchmark: requires valkey-server"]
fn bench_3_lock_vs_valkey() {
    let Some(valkey_bin) = find_binary("valkey-server", VALKEY_FALLBACKS) else {
        println!(
            "SKIP bench_3_lock_vs_valkey: comparator binary `valkey-server` not found in PATH or {VALKEY_FALLBACKS:?}"
        );
        return;
    };

    let rv_mem = RvisorServerGuard::spawn("lk-mem", RvisorMode::Memory);
    let rv_buf = RvisorServerGuard::spawn("lk-buf", RvisorMode::Buffered);
    let rv_fsync = RvisorServerGuard::spawn("lk-fsync", RvisorMode::Fdatasync);
    let vk_mem = ValkeyServerGuard::spawn(&valkey_bin, "lk-mem", ValkeyMode::Memory);
    let vk_aof = ValkeyServerGuard::spawn(&valkey_bin, "lk-aof", ValkeyMode::AofAlways);

    println!(
        "\n=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ==="
    );

    for &(conns, fast_cycles, fast_warm, sync_cycles, sync_warm) in &[
        (1usize, 2_000usize, 200usize, 50usize, 5usize),
        (16usize, 1_000usize, 100usize, 40usize, 5usize),
    ] {
        println!("\n--- [3] Lock acquire+check+release ({conns}c, disjoint keys) ---");
        let r_mem = bench_rvisor_lock_cycles(
            rv_mem.addr(),
            &format!("mem-{conns}c"),
            conns,
            fast_cycles,
            fast_warm,
        );
        let r_buf = bench_rvisor_lock_cycles(
            rv_buf.addr(),
            &format!("buf-{conns}c"),
            conns,
            fast_cycles,
            fast_warm,
        );
        let r_fsync = bench_rvisor_lock_cycles(
            rv_fsync.addr(),
            &format!("fsync-{conns}c"),
            conns,
            sync_cycles,
            sync_warm,
        );
        let v_mem = bench_valkey_lock_cycles(
            vk_mem.addr(),
            &format!("mem-{conns}c"),
            conns,
            fast_cycles,
            fast_warm,
        );
        let v_aof = bench_valkey_lock_cycles(
            vk_aof.addr(),
            &format!("aof-{conns}c"),
            conns,
            sync_cycles,
            sync_warm,
        );

        print_kv_row(
            &format!("rvisor Lock ({conns}c, InMemory log)"),
            "cycles/s",
            r_mem,
            "cycle",
        );
        print_kv_row(
            &format!("rvisor Lock ({conns}c, WAL buffered)"),
            "cycles/s",
            r_buf,
            "cycle",
        );
        print_kv_row(
            &format!("rvisor Lock ({conns}c, WAL fdatasync)"),
            "cycles/s",
            r_fsync,
            "cycle",
        );
        print_kv_row(
            &format!("valkey Lock ({conns}c, appendonly=no)"),
            "cycles/s",
            v_mem,
            "cycle",
        );
        print_kv_row(
            &format!("valkey Lock ({conns}c, appendfsync=always)"),
            "cycles/s",
            v_aof,
            "cycle",
        );
    }
}

// ============================================================================
// Benchmark 4: Ring & Queue vs NATS 2.10 (Core & JetStream)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn bench_rvisor_ring_append_and_fetch(
    addr: SocketAddr,
    name: &str,
    payload_size: usize,
    batch: usize,
    durable: bool,
    append_waves: usize,
    warmup_waves: usize,
    fetch_msgs_target: usize,
) -> (BenchResult, BenchResult) {
    let mut c = connect_rvisor(addr);
    let mut req = CreateOrOpenReq::named(ObjectKind::Ring, "bench", name);
    req.capacity = 65_536;
    req.max_bytes = 512 * 1024 * 1024;
    let ring = c.create_or_open(&req).expect("create ring");

    let items: Vec<Vec<u8>> = (0..batch)
        .map(|i| vec![(i & 0xFF) as u8; payload_size])
        .collect();

    for _ in 0..warmup_waves {
        c.ring_append_batch(ring.object_id, &items, durable)
            .expect("warmup ring append");
    }

    let mut append_lats = Vec::with_capacity(append_waves);
    let t0 = Instant::now();
    for _ in 0..append_waves {
        let tw = Instant::now();
        c.ring_append_batch(ring.object_id, &items, durable)
            .expect("ring append");
        append_lats.push(tw.elapsed().as_nanos() as u64);
    }
    let append_res = summarize_latencies(append_waves * batch, t0.elapsed(), append_lats);

    // Fetch retained entries in batches of `batch`.
    let stats = c.ring_stats(ring.object_id).expect("ring stats");
    let available = stats.tail_seq.saturating_sub(stats.earliest_seq) as usize;
    let to_fetch = available.min(fetch_msgs_target);
    let fetch_waves = (to_fetch / batch).max(1);
    let mut cursor = stats.tail_seq - (fetch_waves * batch) as u64;
    let mut fetch_lats = Vec::with_capacity(fetch_waves);
    let mut fetched_total = 0usize;

    let tf = Instant::now();
    for _ in 0..fetch_waves {
        let tw = Instant::now();
        let resp = c
            .ring_fetch(ring.object_id, "", cursor, batch as u32, 8 * 1024 * 1024, 0)
            .expect("ring fetch");
        assert_eq!(resp.items.len(), batch);
        assert_eq!(resp.items[0].payload.len(), payload_size);
        cursor = resp.next_seq;
        fetched_total += resp.items.len();
        fetch_lats.push(tw.elapsed().as_nanos() as u64);
    }
    let fetch_res = summarize_latencies(fetched_total, tf.elapsed(), fetch_lats);

    let _ = c.delete_object(ring.object_id);
    (append_res, fetch_res)
}

fn bench_rvisor_ring_pipelined_ceiling(
    addr: SocketAddr,
    name: &str,
    payload_size: usize,
    batch: usize,
    pipe: usize,
    waves: usize,
) -> BenchResult {
    let mut c = connect_rvisor(addr);
    let mut req = CreateOrOpenReq::named(ObjectKind::Ring, "bench", name);
    req.capacity = 65_536;
    req.max_bytes = 512 * 1024 * 1024;
    let ring = c.create_or_open(&req).expect("create ring");
    let items: Vec<Vec<u8>> = (0..batch)
        .map(|i| vec![(i & 0xFF) as u8; payload_size])
        .collect();

    // Warmup
    for _ in 0..4 {
        for _ in 0..pipe {
            c.ring_append_batch_pipelined(ring.object_id, &items, false)
                .expect("warmup pipe");
        }
        c.flush().expect("flush");
        for _ in 0..pipe {
            c.recv_ring_append().expect("recv");
        }
    }

    let mut lats = Vec::with_capacity(waves);
    let t0 = Instant::now();
    for _ in 0..waves {
        let tw = Instant::now();
        for _ in 0..pipe {
            c.ring_append_batch_pipelined(ring.object_id, &items, false)
                .expect("pipe append");
        }
        c.flush().expect("flush");
        for _ in 0..pipe {
            c.recv_ring_append().expect("recv");
        }
        lats.push(tw.elapsed().as_nanos() as u64);
    }
    let res = summarize_latencies(waves * pipe * batch, t0.elapsed(), lats);
    let _ = c.delete_object(ring.object_id);
    res
}

/// NATS Core end-to-end pipelined PUB -> server -> SUB throughput (two TCP connections on two
/// threads to prevent kernel TCP send/recv buffer deadlock on large batches).
fn bench_nats_core_pubsub(
    addr: SocketAddr,
    subject: &str,
    payload_size: usize,
    batch: usize,
    waves: usize,
    warmup_waves: usize,
) -> BenchResult {
    let payload = vec![0x77u8; payload_size];
    let subj = subject.to_owned();
    let total_msgs = waves * batch;
    let warmup_msgs = warmup_waves * batch;

    let ready_barrier = Barrier::new(2);
    let start_barrier = Barrier::new(2);

    let (elapsed, pub_lats) = thread::scope(|s| {
        let rb = &ready_barrier;
        let sb = &start_barrier;
        let subj_sub = subj.clone();
        let sub_handle = s.spawn(move || {
            let mut sub = NatsClient::connect(addr).expect("nats sub connect");
            let _sid = sub.sub(&subj_sub).expect("nats sub");
            sub.ping_pong().expect("nats sub ready ping");
            rb.wait();

            for _ in 0..warmup_msgs {
                match sub.read_frame().expect("nats sub warmup read") {
                    NatsFrame::Msg { payload_len, .. } => assert_eq!(payload_len, payload_size),
                    _ => panic!("nats sub warmup unexpected frame"),
                }
            }

            sb.wait();
            for _ in 0..total_msgs {
                match sub.read_frame().expect("nats sub read") {
                    NatsFrame::Msg { payload_len, .. } => assert_eq!(payload_len, payload_size),
                    _ => panic!("nats sub unexpected frame"),
                }
            }
        });

        let mut pub_c = NatsClient::connect(addr).expect("nats pub connect");
        ready_barrier.wait();

        for _ in 0..warmup_waves {
            for _ in 0..batch {
                pub_c
                    .write_pub_raw(&subj, None, &payload)
                    .expect("nats warmup pub");
            }
            pub_c.ping_pong().expect("nats warmup flush+pong");
        }

        let mut lats = Vec::with_capacity(waves);
        start_barrier.wait();
        let t0 = Instant::now();
        for _ in 0..waves {
            let tw = Instant::now();
            for _ in 0..batch {
                pub_c
                    .write_pub_raw(&subj, None, &payload)
                    .expect("nats pub");
            }
            pub_c.ping_pong().expect("nats wave flush+pong");
            lats.push(tw.elapsed().as_nanos() as u64);
        }
        sub_handle.join().expect("nats sub thread panicked");
        (t0.elapsed(), lats)
    });

    summarize_latencies(total_msgs, elapsed, pub_lats)
}

#[allow(clippy::too_many_arguments)]
fn bench_nats_js_stream_append_and_fetch(
    addr: SocketAddr,
    stream_name: &str,
    storage: &str,
    payload_size: usize,
    batch: usize,
    append_waves: usize,
    warmup_waves: usize,
    fetch_msgs_target: usize,
) -> (BenchResult, BenchResult) {
    let mut c = NatsClient::connect(addr).expect("connect nats js");
    let pub_subj = format!("js.{stream_name}.m");
    let ack_inbox = format!("_INBOX.ack.{stream_name}");
    let fetch_inbox = format!("_INBOX.fetch.{stream_name}");
    let _ack_sid = c.sub(&ack_inbox).expect("sub ack");
    let _fetch_sid = c.sub(&fetch_inbox).expect("sub fetch");
    c.ping_pong().expect("sub flush");

    c.js_create_stream(stream_name, &pub_subj, storage, "limits", 65_536)
        .expect("create js stream");
    let payload = vec![0x44u8; payload_size];

    for _ in 0..warmup_waves {
        c.js_publish_batch(&pub_subj, &ack_inbox, &payload, batch)
            .expect("warmup js pub");
    }

    let mut append_lats = Vec::with_capacity(append_waves);
    let t0 = Instant::now();
    for _ in 0..append_waves {
        let tw = Instant::now();
        c.js_publish_batch(&pub_subj, &ack_inbox, &payload, batch)
            .expect("js pub batch");
        append_lats.push(tw.elapsed().as_nanos() as u64);
    }
    let append_res = summarize_latencies(append_waves * batch, t0.elapsed(), append_lats);

    // Pull consumer (ack_policy=none) fetching retained messages in batches of `batch`.
    let consumer = format!("C{stream_name}");
    c.js_create_pull_consumer(stream_name, &consumer, "none", 65_536)
        .expect("create pull consumer");
    let next_subj = format!("$JS.API.CONSUMER.MSG.NEXT.{stream_name}.{consumer}");
    let req_json = format!("{{\"batch\":{batch},\"expires\":5000000000}}");

    let available = ((warmup_waves + append_waves) * batch).min(65_536);
    let to_fetch = available.min(fetch_msgs_target);
    let fetch_waves = (to_fetch / batch).max(1);
    let mut fetch_lats = Vec::with_capacity(fetch_waves);
    let tf = Instant::now();
    for _ in 0..fetch_waves {
        let tw = Instant::now();
        c.js_pull_batch(
            &next_subj,
            &fetch_inbox,
            req_json.as_bytes(),
            batch,
            payload_size,
            None,
        )
        .expect("js pull batch");
        fetch_lats.push(tw.elapsed().as_nanos() as u64);
    }
    let fetch_res = summarize_latencies(fetch_waves * batch, tf.elapsed(), fetch_lats);

    c.js_delete_stream(stream_name).expect("delete js stream");
    (append_res, fetch_res)
}

#[derive(Copy, Clone, Debug)]
struct QueueTriple {
    put: BenchResult,
    consume: BenchResult,
    combined_mps: f64,
}

fn bench_rvisor_queue(
    addr: SocketAddr,
    name: &str,
    payload_size: usize,
    batch: usize,
    total_msgs: usize,
    readers: usize,
    single_reader_fast: bool,
) -> QueueTriple {
    assert_eq!(total_msgs % batch, 0);
    let total_batches = total_msgs / batch;
    let mut prod = connect_rvisor(addr);
    let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "bench", name);
    if single_reader_fast {
        req.obj_flags = OBJ_FLAG_SINGLE_READER;
    }
    let q = prod.create_or_open(&req).expect("create queue");
    let items: Vec<Vec<u8>> = (0..batch)
        .map(|i| vec![(i & 0xFF) as u8; payload_size])
        .collect();

    // Warmup one put+consume cycle
    prod.queue_put_batch(q.object_id, &items, false)
        .expect("warmup q put");
    let got = prod
        .queue_get(
            q.object_id,
            "warm",
            batch as u32,
            0,
            if single_reader_fast { 0 } else { 30_000 },
            false,
        )
        .expect("warmup q get");
    assert_eq!(got.len(), batch);
    if !single_reader_fast {
        let dids: Vec<u64> = got.iter().map(|d| d.delivery_id).collect();
        prod.queue_ack(q.object_id, &dids, false)
            .expect("warmup q ack");
    }

    // Phase 1: Timed put of `total_msgs`
    let mut put_lats = Vec::with_capacity(total_batches);
    let tp = Instant::now();
    for _ in 0..total_batches {
        let tw = Instant::now();
        prod.queue_put_batch(q.object_id, &items, false)
            .expect("q put");
        put_lats.push(tw.elapsed().as_nanos() as u64);
    }
    let put_elapsed = tp.elapsed();
    let put_res = summarize_latencies(total_msgs, put_elapsed, put_lats);

    // Phase 2: Timed consume (+ explicit ack when !single_reader_fast) across `readers` threads
    let next_batch = AtomicUsize::new(0);
    let consumed_total = AtomicUsize::new(0);
    let start_barrier = Barrier::new(readers + 1);
    let end_barrier = Barrier::new(readers + 1);
    let (consume_elapsed, consume_lats) = thread::scope(|s| {
        let mut handles = Vec::with_capacity(readers);
        for tid in 0..readers {
            let nb = &next_batch;
            let done = &consumed_total;
            let sb = &start_barrier;
            let eb = &end_barrier;
            handles.push(s.spawn(move || {
                let mut c = connect_rvisor(addr);
                let cid = format!("r-{tid}");
                let mut dids = Vec::with_capacity(batch);
                let mut lats = Vec::with_capacity(total_batches / readers + 4);
                sb.wait();
                loop {
                    let idx = nb.fetch_add(1, Ordering::Relaxed);
                    if idx >= total_batches {
                        break;
                    }
                    let tw = Instant::now();
                    let got = c
                        .queue_get(
                            q.object_id,
                            &cid,
                            batch as u32,
                            0,
                            if single_reader_fast { 0 } else { 30_000 },
                            false,
                        )
                        .expect("q get");
                    assert_eq!(got.len(), batch);
                    assert_eq!(got[0].payload.len(), payload_size);
                    if !single_reader_fast {
                        dids.clear();
                        dids.extend(got.iter().map(|d| d.delivery_id));
                        let acked = c.queue_ack(q.object_id, &dids, false).expect("q ack");
                        assert_eq!(acked as usize, batch);
                    }
                    lats.push(tw.elapsed().as_nanos() as u64);
                    done.fetch_add(got.len(), Ordering::Relaxed);
                }
                eb.wait();
                lats
            }));
        }
        start_barrier.wait();
        let tc = Instant::now();
        end_barrier.wait();
        let consume_elapsed = tc.elapsed();

        let mut merged = Vec::new();
        for h in handles {
            merged.extend(h.join().expect("queue reader panicked"));
        }
        (consume_elapsed, merged)
    });

    assert_eq!(consumed_total.load(Ordering::Relaxed), total_msgs);
    let stats = prod.queue_stats(q.object_id).expect("queue stats");
    assert_eq!(stats.queued, 0);
    assert_eq!(stats.in_flight, 0);
    let _ = prod.delete_object(q.object_id);

    let consume_res = summarize_latencies(total_msgs, consume_elapsed, consume_lats);
    let combined_mps = total_msgs as f64 / (put_elapsed + consume_elapsed).as_secs_f64();
    QueueTriple {
        put: put_res,
        consume: consume_res,
        combined_mps,
    }
}

#[allow(clippy::too_many_arguments)]
fn bench_nats_js_queue(
    addr: SocketAddr,
    stream_name: &str,
    retention: &str,
    ack_policy: &str,
    payload_size: usize,
    batch: usize,
    total_msgs: usize,
    readers: usize,
) -> QueueTriple {
    assert_eq!(total_msgs % batch, 0);
    let total_batches = total_msgs / batch;
    let explicit_ack = ack_policy == "explicit";

    let mut prod = NatsClient::connect(addr).expect("connect nats queue prod");
    let pub_subj = format!("q.{stream_name}.m");
    let ack_inbox = format!("_INBOX.qack.{stream_name}");
    let _ack_sid = prod.sub(&ack_inbox).expect("sub qack");
    prod.ping_pong().expect("sub flush");

    prod.js_create_stream(stream_name, &pub_subj, "memory", retention, 65_536)
        .expect("create js queue stream");
    let consumer = format!("Q{stream_name}");
    prod.js_create_pull_consumer(stream_name, &consumer, ack_policy, 65_536)
        .expect("create js queue consumer");

    let payload = vec![0x66u8; payload_size];
    let next_subj = format!("$JS.API.CONSUMER.MSG.NEXT.{stream_name}.{consumer}");
    let req_json = format!("{{\"batch\":{batch},\"expires\":5000000000}}");

    // Warmup one batch
    prod.js_publish_batch(&pub_subj, &ack_inbox, &payload, batch)
        .expect("warmup js q pub");
    {
        let mut w = NatsClient::connect(addr).expect("connect warmup reader");
        let finbox = format!("_INBOX.qwarm.{stream_name}");
        let _sid = w.sub(&finbox).expect("sub warm");
        w.ping_pong().expect("flush warm");
        let mut replies = Vec::with_capacity(batch);
        w.js_pull_batch(
            &next_subj,
            &finbox,
            req_json.as_bytes(),
            batch,
            payload_size,
            if explicit_ack {
                Some(&mut replies)
            } else {
                None
            },
        )
        .expect("warmup js q pull");
    }

    // Phase 1: Timed publish of `total_msgs`
    let mut put_lats = Vec::with_capacity(total_batches);
    let tp = Instant::now();
    for _ in 0..total_batches {
        let tw = Instant::now();
        prod.js_publish_batch(&pub_subj, &ack_inbox, &payload, batch)
            .expect("js q pub");
        put_lats.push(tw.elapsed().as_nanos() as u64);
    }
    let put_elapsed = tp.elapsed();
    let put_res = summarize_latencies(total_msgs, put_elapsed, put_lats);

    // Phase 2: Timed pull (+ explicit `+ACK` when explicit_ack) across `readers` threads
    let next_batch = AtomicUsize::new(0);
    let consumed_total = AtomicUsize::new(0);
    let start_barrier = Barrier::new(readers + 1);
    let end_barrier = Barrier::new(readers + 1);
    let (consume_elapsed, consume_lats) = thread::scope(|s| {
        let mut handles = Vec::with_capacity(readers);
        for tid in 0..readers {
            let nb = &next_batch;
            let done = &consumed_total;
            let sb = &start_barrier;
            let eb = &end_barrier;
            let ns = &next_subj;
            let rj = &req_json;
            handles.push(s.spawn(move || {
                let mut c = NatsClient::connect(addr).expect("connect nats consumer");
                let finbox = format!("_INBOX.qf.{stream_name}.{tid}");
                let _sid = c.sub(&finbox).expect("sub fetch");
                c.ping_pong().expect("flush fetch sub");
                let mut replies = Vec::with_capacity(batch);
                let mut lats = Vec::with_capacity(total_batches / readers + 4);
                sb.wait();
                loop {
                    let idx = nb.fetch_add(1, Ordering::Relaxed);
                    if idx >= total_batches {
                        break;
                    }
                    let tw = Instant::now();
                    c.js_pull_batch(
                        ns,
                        &finbox,
                        rj.as_bytes(),
                        batch,
                        payload_size,
                        if explicit_ack {
                            Some(&mut replies)
                        } else {
                            None
                        },
                    )
                    .expect("js q pull");
                    lats.push(tw.elapsed().as_nanos() as u64);
                    done.fetch_add(batch, Ordering::Relaxed);
                }
                eb.wait();
                lats
            }));
        }
        start_barrier.wait();
        let tc = Instant::now();
        end_barrier.wait();
        let consume_elapsed = tc.elapsed();

        let mut merged = Vec::new();
        for h in handles {
            merged.extend(h.join().expect("nats consumer panicked"));
        }
        (consume_elapsed, merged)
    });

    assert_eq!(consumed_total.load(Ordering::Relaxed), total_msgs);
    prod.js_delete_stream(stream_name)
        .expect("delete js queue stream");

    let consume_res = summarize_latencies(total_msgs, consume_elapsed, consume_lats);
    let combined_mps = total_msgs as f64 / (put_elapsed + consume_elapsed).as_secs_f64();
    QueueTriple {
        put: put_res,
        consume: consume_res,
        combined_mps,
    }
}

fn print_queue_row(label: &str, t: QueueTriple) {
    println!(
        "  {label:<54} e2e={:>9.0} msgs/s | put={:>9.0} (p50={:>6.1}us) | consume={:>9.0} (p50={:>6.1}us, p99={:>7.1}us)",
        t.combined_mps,
        t.put.rate,
        t.put.p50_us,
        t.consume.rate,
        t.consume.p50_us,
        t.consume.p99_us,
    );
}

#[test]
#[ignore = "benchmark: requires nats-server"]
fn bench_4_ring_and_queue_vs_nats() {
    let Some(nats_bin) = find_binary("nats-server", NATS_FALLBACKS) else {
        println!(
            "SKIP bench_4_ring_and_queue_vs_nats: comparator binary `nats-server` not found in PATH or {NATS_FALLBACKS:?}"
        );
        return;
    };

    let rv_mem = RvisorServerGuard::spawn("ring-mem", RvisorMode::Memory);
    let rv_buf = RvisorServerGuard::spawn("ring-buf", RvisorMode::Buffered);
    let rv_fsync = RvisorServerGuard::spawn("ring-fsync", RvisorMode::Fdatasync);
    let nats_std = NatsServerGuard::spawn(&nats_bin, "std", NatsMode::Standard);
    let nats_sync = NatsServerGuard::spawn(&nats_bin, "sync", NatsMode::SyncAlways);

    println!("\n=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===");

    // 4A. Ring Append & Fetch across 64B, 256B, 1KiB, 4KiB and batch=64, 256, 1024
    let mut stream_seq = 0u64;
    for &payload_size in &[64usize, 256usize, 1024usize, 4096usize] {
        println!("\n--- [4A] Ring Append & Fetch ({payload_size}B) ---");
        let fast_total = if payload_size <= 256 {
            32_768usize
        } else if payload_size == 1024 {
            16_384usize
        } else {
            8_192usize
        };
        let js_total = if payload_size <= 1024 {
            16_384usize
        } else {
            8_192usize
        };

        for &batch in &[64usize, 256usize, 1024usize] {
            let fast_waves = (fast_total / batch).max(8);
            let fast_warm = (fast_waves / 8).clamp(2, 16);
            let js_waves = (js_total / batch).max(8);
            let js_warm = (js_waves / 8).clamp(2, 8);
            let fsync_waves = 32usize;
            let fsync_warm = 4usize;

            println!("  [payload={payload_size}B, batch={batch}]");

            // In-memory / non-persistent comparators:
            // rvisor Ring (durable=false) vs NATS Core (PUB/SUB) vs NATS JetStream Memory
            let (rv_m_app, rv_m_fet) = bench_rvisor_ring_append_and_fetch(
                rv_mem.addr(),
                &format!("rm-{payload_size}-{batch}"),
                payload_size,
                batch,
                false,
                fast_waves,
                fast_warm,
                js_total,
            );
            let nats_core = bench_nats_core_pubsub(
                nats_std.addr(),
                &format!("core.p{payload_size}.b{batch}"),
                payload_size,
                batch,
                fast_waves,
                fast_warm,
            );
            stream_seq += 1;
            let (js_m_app, js_m_fet) = bench_nats_js_stream_append_and_fetch(
                nats_std.addr(),
                &format!("RM{stream_seq}"),
                "memory",
                payload_size,
                batch,
                js_waves,
                js_warm,
                js_total,
            );

            // Durable comparators:
            // (a) Buffered file/WAL (OS page cache): rvisor WalBuffered vs NATS JS File (default sync_interval=2m)
            let (rv_b_app, rv_b_fet) = bench_rvisor_ring_append_and_fetch(
                rv_buf.addr(),
                &format!("rb-{payload_size}-{batch}"),
                payload_size,
                batch,
                true,
                js_waves,
                js_warm,
                js_total,
            );
            stream_seq += 1;
            let (js_f_app, js_f_fet) = bench_nats_js_stream_append_and_fetch(
                nats_std.addr(),
                &format!("RF{stream_seq}"),
                "file",
                payload_size,
                batch,
                js_waves,
                js_warm,
                js_total,
            );

            // (b) Strict fsync/fdatasync durability: rvisor WalFdatasyncGroupCommit vs NATS JS File (sync_interval=always)
            let (rv_f_app, rv_f_fet) = bench_rvisor_ring_append_and_fetch(
                rv_fsync.addr(),
                &format!("rf-{payload_size}-{batch}"),
                payload_size,
                batch,
                true,
                fsync_waves,
                fsync_warm,
                fsync_waves * batch,
            );
            // NATS JS `sync_interval: always` fsyncs every single message (~1.4ms/msg on WSL2),
            // so calibrate wave count so each cell takes ~0.3-1.4s instead of minutes.
            let nats_sync_waves = match batch {
                64 => 4usize,
                256 => 2usize,
                _ => 1usize,
            };
            stream_seq += 1;
            let (js_fs_app, js_fs_fet) = bench_nats_js_stream_append_and_fetch(
                nats_sync.addr(),
                &format!("RS{stream_seq}"),
                "file",
                payload_size,
                batch,
                nats_sync_waves,
                1,
                nats_sync_waves * batch,
            );

            print_msg_row(
                "rvisor Ring append  (mem, durable=false)",
                rv_m_app,
                payload_size,
                "batch",
            );
            print_msg_row(
                "nats Core PUB+SUB   (non-persistent, pipelined)",
                nats_core,
                payload_size,
                "batch",
            );
            print_msg_row(
                "nats JS Memory pub  (bounded stream, pipelined)",
                js_m_app,
                payload_size,
                "batch",
            );
            print_msg_row(
                "rvisor Ring append  (WAL buffered, durable=true)",
                rv_b_app,
                payload_size,
                "batch",
            );
            print_msg_row(
                "nats JS File pub    (default sync=2m, buffered)",
                js_f_app,
                payload_size,
                "batch",
            );
            print_msg_row(
                "rvisor Ring append  (WAL fdatasync, durable=true)",
                rv_f_app,
                payload_size,
                "batch",
            );
            print_msg_row(
                "nats JS File pub    (sync_interval=always fsync)",
                js_fs_app,
                payload_size,
                "batch",
            );
            print_msg_row(
                "rvisor Ring fetch   (mem, durable=false)",
                rv_m_fet,
                payload_size,
                "batch",
            );
            print_msg_row(
                "nats JS Memory pull (ack_policy=none)",
                js_m_fet,
                payload_size,
                "batch",
            );
            print_msg_row(
                "rvisor Ring fetch   (WAL buffered)",
                rv_b_fet,
                payload_size,
                "batch",
            );
            print_msg_row(
                "nats JS File pull   (default sync=2m)",
                js_f_fet,
                payload_size,
                "batch",
            );
            print_msg_row(
                "rvisor Ring fetch   (WAL fdatasync)",
                rv_f_fet,
                payload_size,
                "batch",
            );
            print_msg_row(
                "nats JS File pull   (sync_interval=always)",
                js_fs_fet,
                payload_size,
                "batch",
            );
        }
    }

    // Also measure rvisor pipelined-batch Ring ceiling (pipe=8) for cross-reference with BENCHMARKS.md
    println!("\n--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---");
    for &(payload_size, batch, waves) in &[(64usize, 1024usize, 64usize), (1024, 256, 64)] {
        let res = bench_rvisor_ring_pipelined_ceiling(
            rv_mem.addr(),
            &format!("rpipe-{payload_size}-{batch}"),
            payload_size,
            batch,
            8,
            waves,
        );
        print_msg_row(
            &format!("rvisor Ring append  ({payload_size}B, B={batch}, pipe=8, mem)"),
            res,
            payload_size,
            "wave",
        );
    }

    // 4B. Queue single-reader vs 4 competing readers + explicit ack
    println!("\n--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---");
    for &payload_size in &[64usize, 1024usize] {
        let total_msgs = if payload_size <= 64 {
            16_384usize
        } else {
            8_192usize
        };
        for &batch in &[64usize, 256usize] {
            println!("  [payload={payload_size}B, batch={batch}, total={total_msgs} msgs]");

            let rv_sr = bench_rvisor_queue(
                rv_mem.addr(),
                &format!("q-sr-{payload_size}-{batch}"),
                payload_size,
                batch,
                total_msgs,
                1,
                true,
            );
            let rv_1c_ack = bench_rvisor_queue(
                rv_mem.addr(),
                &format!("q-1c-ack-{payload_size}-{batch}"),
                payload_size,
                batch,
                total_msgs,
                1,
                false,
            );
            stream_seq += 1;
            let js_lim_noack = bench_nats_js_queue(
                nats_std.addr(),
                &format!("QL{stream_seq}"),
                "limits",
                "none",
                payload_size,
                batch,
                total_msgs,
                1,
            );
            stream_seq += 1;
            let js_wq_1c = bench_nats_js_queue(
                nats_std.addr(),
                &format!("QW1S{stream_seq}"),
                "workqueue",
                "explicit",
                payload_size,
                batch,
                total_msgs,
                1,
            );

            let rv_4c = bench_rvisor_queue(
                rv_mem.addr(),
                &format!("q-4c-{payload_size}-{batch}"),
                payload_size,
                batch,
                total_msgs,
                4,
                false,
            );
            stream_seq += 1;
            let js_wq_4c = bench_nats_js_queue(
                nats_std.addr(),
                &format!("QW4S{stream_seq}"),
                "workqueue",
                "explicit",
                payload_size,
                batch,
                total_msgs,
                4,
            );

            print_queue_row("rvisor Queue 1-reader (single_reader=true, no-ack)", rv_sr);
            print_queue_row(
                "rvisor Queue 1-reader (multi-reader + explicit ack)",
                rv_1c_ack,
            );
            print_queue_row("nats JS Limits 1-reader (ack_policy=none)", js_lim_noack);
            print_queue_row("nats JS WorkQueue 1-reader (ack_policy=explicit)", js_wq_1c);
            print_queue_row("rvisor Queue 4-readers (competing + explicit ack)", rv_4c);
            print_queue_row("nats JS WorkQueue 4-readers (competing + +ACK)", js_wq_4c);
        }
    }
}

// ============================================================================
// Benchmark 5: durable write rows only, rvisor WAL against Valkey appendfsync=always
// ============================================================================

const BENCH_5_ROWS: usize = 5;
const BENCH_5_CONNS: [usize; 3] = [1, 4, 16];

/// `(ops per client for P=1 rows, waves for P=16, 64-key batches, lock cycles)`.
fn bench_5_sizes(conns: usize) -> (usize, usize, usize, usize) {
    match conns {
        1 => (2_000, 300, 300, 500),
        4 => (1_000, 200, 250, 300),
        _ => (600, 150, 200, 150),
    }
}

/// `RVISOR_BENCH_TRIAL`, or the clock when unset.
fn bench_5_trial() -> u64 {
    env::var("RVISOR_BENCH_TRIAL")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        })
}

/// Server order for trial `k`, row `row`: `(k + row + s*i) mod n` for `i` in `0..n`, where the
/// stride `s` is the `k`-th (cyclically) of the strides in `1..n` coprime to `n`, so every order
/// is a full cycle. For a prime `n` the strides are `1..n` and `s = 1 + k mod (n - 1)`: in any row,
/// trials `0..n-1` put a different server first and no server directly before another twice. For
/// other `n` only the coprime strides are used, so fewer trials vary the adjacencies.
fn bench_5_order(n: usize, trial: u64, row: u64) -> Vec<usize> {
    fn gcd(a: usize, b: usize) -> usize {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    let strides: Vec<usize> = (1..n).filter(|&s| gcd(s, n) == 1).collect();
    if strides.is_empty() {
        return (0..n).collect();
    }
    let k = (trial % n as u64) as usize;
    let shift = (row % n as u64) as usize;
    let s = strides[(trial % strides.len() as u64) as usize];
    (0..n).map(|i| (k + shift + s * i) % n).collect()
}

#[test]
fn bench_5_order_for_7_servers_varies_first_place_and_adjacency_over_6_trials() {
    for row in 0..20 {
        let orders: Vec<Vec<usize>> = (0..6).map(|k| bench_5_order(7, k, row)).collect();
        for o in &orders {
            let mut sorted = o.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..7).collect::<Vec<_>>(), "row {row}: {o:?}");
        }
        let mut firsts: Vec<usize> = orders.iter().map(|o| o[0]).collect();
        firsts.sort_unstable();
        firsts.dedup();
        assert_eq!(firsts.len(), 6, "row {row}: a server ran first twice");
        let mut pairs: Vec<(usize, usize)> = orders
            .iter()
            .flat_map(|o| o.windows(2).map(|w| (w[0], w[1])))
            .collect();
        pairs.sort_unstable();
        pairs.dedup();
        assert_eq!(pairs.len(), 6 * 6, "row {row}: an adjacency repeated");
    }
}

#[test]
fn bench_5_order_uses_only_full_cycles_when_strides_share_a_factor() {
    for n in [1, 2, 4, 5, 6, 8, 9] {
        for k in 0..12 {
            let mut o = bench_5_order(n, k, k / 3);
            o.sort_unstable();
            assert_eq!(o, (0..n).collect::<Vec<_>>(), "n {n} trial {k}");
        }
    }
}

fn create_bench_5_objects(addr: SocketAddr) -> (u64, u64) {
    let mut c = connect_rvisor(addr);
    let cnt = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "bench", "c5"))
        .expect("create counter")
        .object_id;
    let dict = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d5"))
        .expect("create dict")
        .object_id;
    (cnt, dict)
}

/// Run `row` of bench 5 against an rvisor server; returns `(row name, unit, result, latency
/// label)`.
fn bench_5_rvisor_row(
    row: usize,
    conns: usize,
    addr: SocketAddr,
    (cnt, dict): (u64, u64),
    lock_tag: &str,
) -> (String, &'static str, BenchResult, &'static str) {
    let (p1, p16, batches, cycles) = bench_5_sizes(conns);
    match row {
        0 => (
            format!("CounterAdd {conns}c P=1 "),
            "ops/s",
            bench_rvisor_counter(addr, cnt, conns, 1, true, p1, p1 / 10),
            "op",
        ),
        1 => (
            format!("CounterAdd {conns}c P=16"),
            "ops/s",
            bench_rvisor_counter(addr, cnt, conns, 16, true, p16, p16 / 10),
            "wave",
        ),
        2 => (
            format!("DictPut    {conns}c P=1 "),
            "ops/s",
            bench_rvisor_dict_single(addr, dict, conns, 1, 64, true, false, p1, p1 / 10),
            "op",
        ),
        3 => (
            format!("DictPut    {conns}c B=64"),
            "keys/s",
            bench_rvisor_dict_batch(
                addr,
                dict,
                conns,
                64,
                64,
                true,
                false,
                batches,
                batches / 10,
            ),
            "batch",
        ),
        _ => (
            format!("Lock       {conns}c     "),
            "cyc/s",
            bench_rvisor_lock_cycles(addr, lock_tag, conns, cycles, cycles / 10),
            "cycle",
        ),
    }
}

fn bench_5_valkey_row(
    row: usize,
    conns: usize,
    addr: SocketAddr,
) -> (String, &'static str, BenchResult, &'static str) {
    let (p1, p16, batches, cycles) = bench_5_sizes(conns);
    match row {
        0 => (
            format!("INCRBY     {conns}c P=1 "),
            "ops/s",
            bench_valkey_incrby(addr, b"c5", conns, 1, p1, p1 / 10),
            "op",
        ),
        1 => (
            format!("INCRBY     {conns}c P=16"),
            "ops/s",
            bench_valkey_incrby(addr, b"c5", conns, 16, p16, p16 / 10),
            "wave",
        ),
        2 => (
            format!("SET        {conns}c P=1 "),
            "ops/s",
            bench_valkey_single(addr, conns, 1, 64, false, p1, p1 / 10),
            "op",
        ),
        3 => (
            format!("MSET       {conns}c B=64"),
            "keys/s",
            bench_valkey_mset_mget(addr, conns, 64, 64, false, batches, batches / 10),
            "batch",
        ),
        _ => (
            format!("Lock       {conns}c     "),
            "cyc/s",
            bench_valkey_lock_cycles(addr, &format!("c5-{conns}c"), conns, cycles, cycles / 10),
            "cycle",
        ),
    }
}

/// Every durable write row, with each WAL group committer (`RVISOR_DATA_WAL_COMMIT`) in its
/// own server process, against Valkey `appendfsync=always`.
#[test]
#[ignore = "benchmark: requires valkey-server"]
fn bench_5_durable_writes() {
    let Some(valkey_bin) = find_binary("valkey-server", VALKEY_FALLBACKS) else {
        println!(
            "SKIP bench_5_durable_writes: comparator binary `valkey-server` not found in PATH or {VALKEY_FALLBACKS:?}"
        );
        return;
    };
    let mut rvisor = vec![(
        "rvisor WAL buffered".to_string(),
        RvisorServerGuard::spawn("c5-buf", RvisorMode::Buffered),
    )];
    for c in WalCommitter::ALL {
        rvisor.push((
            format!("rvisor fsync {}", c.name()),
            RvisorServerGuard::spawn(&format!("c5-{}", c.name()), RvisorMode::FdatasyncWith(c)),
        ));
    }
    let vk = ValkeyServerGuard::spawn(&valkey_bin, "c5-aof", ValkeyMode::AofAlways);
    let ids: Vec<(u64, u64)> = rvisor
        .iter()
        .map(|(_, srv)| create_bench_5_objects(srv.addr()))
        .collect();
    let vk_label = "valkey appendfsync=always";
    let trial = bench_5_trial();
    let servers = rvisor.len() + 1;
    let mut row_index = 0;

    println!(
        "\n=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ==="
    );
    println!(
        "(row r of trial k runs servers (k + r + s*i) mod n, stride s from k; RVISOR_BENCH_TRIAL={trial})"
    );
    for conns in BENCH_5_CONNS {
        println!("\n--- [5] {conns} client(s) ---");
        for row in 0..BENCH_5_ROWS {
            let order = bench_5_order(servers, trial, row_index);
            row_index += 1;
            for i in order {
                let (name, unit, res, lat, label) = match rvisor.get(i) {
                    Some((label, srv)) => {
                        let tag = format!("c5-{i}-{conns}c");
                        let (name, unit, res, lat) =
                            bench_5_rvisor_row(row, conns, srv.addr(), ids[i], &tag);
                        (name, unit, res, lat, label.as_str())
                    }
                    None => {
                        let (name, unit, res, lat) = bench_5_valkey_row(row, conns, vk.addr());
                        (name, unit, res, lat, vk_label)
                    }
                };
                print_kv_row(&format!("{name}  {label}"), unit, res, lat);
            }
        }
    }
}

/// Group-commit counters per committer and bench 5 row. Each committer runs in an in-process
/// server (client and server threads share the process, unlike `bench_5_durable_writes`), so
/// read the throughput columns there and the counters here. Counts include each row's warm-up.
#[test]
#[ignore = "benchmark: group-commit counters"]
fn bench_5_commit_counters() {
    let extra_sync_us: u64 = env::var("RVISOR_BENCH_SYNC_DELAY_US")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(0);
    let servers: Vec<_> = WalCommitter::ALL
        .into_iter()
        .map(|c| {
            let tmp = TempDirGuard::new(&format!("c5-counters-{}", c.name()));
            let log = Arc::new(
                LocalWalDataLog::open_with_committer(
                    tmp.path(),
                    DurabilityMode::WalFdatasyncGroupCommit,
                    c,
                )
                .expect("open WAL"),
            );
            log.set_bench_sync_delay(Duration::from_micros(extra_sync_us));
            let svc = Arc::new(
                DataService::open(
                    DataServiceConfig::default(),
                    log.clone(),
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .expect("open service"),
            );
            let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
                .expect("bind server")
                .spawn();
            let BoundAddress::Tcp(addr) = handle.bound_addr() else {
                unreachable!("bound a TCP listener")
            };
            let addr = *addr;
            let ids = create_bench_5_objects(addr);
            (c, log, handle, addr, ids, tmp)
        })
        .collect();
    let trial = bench_5_trial();
    let mut row_index = 0;
    println!(
        "\n=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US={extra_sync_us} after each fdatasync) ==="
    );
    println!(
        "(row r of trial k runs committers (k + r + s*i) mod n, stride s from k; RVISOR_BENCH_TRIAL={trial})"
    );
    println!(
        "(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)"
    );
    for conns in BENCH_5_CONNS {
        println!("\n--- [5] {conns} client(s) ---");
        for row in 0..BENCH_5_ROWS {
            let order = bench_5_order(servers.len(), trial, row_index);
            row_index += 1;
            for i in order {
                let (c, log, _, addr, ids, _) = &servers[i];
                let before = log.commit_stats().expect("group commit");
                let t0 = Instant::now();
                let tag = format!("c5-{conns}c-{row}");
                let (name, unit, res, lat) = bench_5_rvisor_row(row, conns, *addr, *ids, &tag);
                let secs = t0.elapsed().as_secs_f64();
                let st = log.commit_stats().expect("group commit");
                print_kv_row(&format!("{name}  {}", c.name()), unit, res, lat);
                print_commit_counters(&before, &st, secs);
            }
        }
    }
}

fn print_commit_counters(before: &CommitStats, after: &CommitStats, secs: f64) {
    let d = |f: fn(&CommitStats) -> u64| f(after) - f(before);
    let syncs = d(|s| s.syncs).max(1) as f64;
    let mean_us = |ns: u64, n: u64| {
        if n == 0 {
            0.0
        } else {
            ns as f64 / n as f64 / 1e3
        }
    };
    let (coalesces, gaps, wakes) = (d(|s| s.coalesces), d(|s| s.gaps), d(|s| s.wakes));
    println!(
        "      syncs/s={:>7.0} rec/sync={:>6.2} wr/sync={:>5.2} sync={:>7.1}us coalesce={:>3.0}% {:>6.1}us gap={:>3.0}% {:>6.1}us wake={:>6.1}us",
        syncs / secs,
        d(|s| s.records) as f64 / syncs,
        d(|s| s.writers) as f64 / syncs,
        d(|s| s.sync_ns) as f64 / syncs / 1e3,
        coalesces as f64 * 100.0 / syncs,
        mean_us(d(|s| s.coalesce_ns), coalesces),
        gaps as f64 * 100.0 / syncs,
        mean_us(d(|s| s.gap_ns), gaps),
        mean_us(d(|s| s.wake_ns), wakes),
    );
}
