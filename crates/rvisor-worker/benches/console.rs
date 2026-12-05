#![forbid(unsafe_code)]

//! What the control plane adds to a console, measured at the client end of the API.
//!
//! `cargo bench -p rvisor-worker --bench console`
//!
//! - keystroke: one byte in, its echo out. Through `rvisor-infra-api` (HTTP upgrade relay),
//!   the real `rvisor-worker` binary and a stand-in warden (this binary) whose guest echoes
//!   stdin to stdout, against the same echo loop over a bare pipe pair. p50 / p99.
//! - bulk: the guest writes 64 MiB, the client reads it; same two paths.
//! - consoles: idle memory per job and wake-up latency of a reader thread per job against
//!   the worker's one poll loop (`ConsoleHub`), with 1000 idle consoles present.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs};

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::console::{
    CONSOLE_EXIT, CONSOLE_OUTPUT, CONSOLE_START, CONSOLE_STDIN, put_console_frame,
};
use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader, HashAlgorithm,
    HostArch, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, PlacementRecord, RECORD_VERSION, RuntimeControlMessage, SpawnBatch, SpawnItem,
    SpawnMode, SpawnSource, WorkerMessage,
};
use rvisor_worker::console::{Console, ConsoleHub};

const KEYSTROKES: usize = 2000;
const TRIALS: usize = 3;
const BULK: usize = 64 << 20;
const IDLE_CONSOLES: usize = 1000;
const LEADER: LeaderTerm = LeaderTerm(3);
const LEASE: LeaseTerm = LeaseTerm(5);
const EPOCH: PlacementEpoch = PlacementEpoch(1);
const WAIT: Duration = Duration::from_secs(30);

fn main() {
    match env::var("RVISOR_CONSOLE_BENCH_ROLE").as_deref() {
        Ok("warden") => return warden(),
        Ok(mode) if mode.starts_with("guest-") => return guest(&mode[6..]),
        _ => {}
    }
    println!("=== rvisor-worker console benchmark ===");
    println!(
        "keystrokes per trial: {KEYSTROKES}, bulk: {} MiB, idle consoles: {IDLE_CONSOLES}",
        BULK >> 20
    );
    let stack = Stack::start();
    for trial in 1..=TRIALS {
        println!("--- trial {trial} ---");
        let mut pipe = BarePipe::spawn("echo");
        let job = stack.create(true);
        let mut stream = stack.attach(job);
        stream.until_output(b"$ ");
        let mut piped = Vec::with_capacity(KEYSTROKES);
        let mut stacked = Vec::with_capacity(KEYSTROKES);
        for i in 0..KEYSTROKES {
            let key = [b'a' + (i % 26) as u8];
            piped.push(pipe.round_trip(key[0]));
            stacked.push(stream.round_trip(key[0]));
        }
        report("keystroke bare pipe", &mut piped);
        report("keystroke api+worker", &mut stacked);
        drop(stream);
        stack.terminate(job);

        let (bytes, dt) = BarePipe::spawn("bulk").bulk();
        println!(
            "bulk bare pipe: {} MiB in {:.1} ms = {:.0} MiB/s",
            bytes >> 20,
            ms(dt),
            mib_per_s(bytes, dt)
        );
        let job = stack.create(false);
        let mut stream = stack.attach(job);
        let (bytes, starts, dt) = stream.bulk();
        println!(
            "bulk api+worker: {} of {} bytes ({} Start frames) in {:.1} ms = {:.0} MiB/s",
            bytes,
            BULK,
            starts,
            ms(dt),
            mib_per_s(bytes, dt)
        );
    }
    drop(stack);
    for trial in 1..=TRIALS {
        println!("--- consoles trial {trial} ---");
        consoles();
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn mib_per_s(bytes: usize, d: Duration) -> f64 {
    bytes as f64 / (1 << 20) as f64 / d.as_secs_f64()
}

fn report(name: &str, samples: &mut [Duration]) {
    samples.sort();
    let pct = |p: usize| samples[(samples.len() * p / 100).min(samples.len() - 1)];
    println!(
        "{name}: p50 {:.1} us, p99 {:.1} us",
        pct(50).as_secs_f64() * 1e6,
        pct(99).as_secs_f64() * 1e6
    );
}

// ---------------------------------------------------------------------------
// Guest loops: echo, or wait for one byte and write BULK bytes.
// ---------------------------------------------------------------------------

fn run_guest<R: Read, W: Write>(mode: &str, mut input: R, mut out: W) {
    out.write_all(b"$ ").unwrap();
    out.flush().unwrap();
    let mut buf = [0u8; 4096];
    if mode == "bulk" {
        if input.read(&mut buf).unwrap_or(0) == 0 {
            return;
        }
        let chunk = vec![b'z'; 64 * 1024];
        for _ in 0..BULK / chunk.len() {
            if out.write_all(&chunk).and_then(|()| out.flush()).is_err() {
                return;
            }
        }
        return;
    }
    loop {
        match input.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
                    return;
                }
            }
        }
    }
}

fn guest(mode: &str) {
    run_guest(mode, std::io::stdin().lock(), std::io::stdout().lock());
}

struct BarePipe {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl BarePipe {
    fn spawn(mode: &str) -> Self {
        let mut child = Command::new(env::current_exe().unwrap())
            .env("RVISOR_CONSOLE_BENCH_ROLE", format!("guest-{mode}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut prompt = [0u8; 2];
        stdout.read_exact(&mut prompt).unwrap();
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn round_trip(&mut self, key: u8) -> Duration {
        let t0 = Instant::now();
        self.stdin.write_all(&[key]).unwrap();
        let mut b = [0u8; 1];
        self.stdout.read_exact(&mut b).unwrap();
        let dt = t0.elapsed();
        assert_eq!(b[0], key);
        dt
    }

    fn bulk(mut self) -> (usize, Duration) {
        let t0 = Instant::now();
        self.stdin.write_all(b"g").unwrap();
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0;
        while total < BULK {
            match self.stdout.read(&mut buf).unwrap() {
                0 => break,
                n => total += n,
            }
        }
        (total, t0.elapsed())
    }
}

impl Drop for BarePipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------
// Stand-in warden: the control socket, and the guest loop on its stdio.
// ---------------------------------------------------------------------------

fn arg_after(args: &[String], flag: &str) -> PathBuf {
    let i = args.iter().position(|a| a == flag).unwrap();
    PathBuf::from(&args[i + 1])
}

fn read_warden_msg(s: &mut UnixStream, buf: &mut Vec<u8>) -> Option<Option<RuntimeControlMessage>> {
    loop {
        if buf.len() >= FrameHeader::WIRE_LEN {
            let hdr = FrameHeader::decode(&buf[..FrameHeader::WIRE_LEN]).unwrap();
            let total = FrameHeader::WIRE_LEN + hdr.payload_len as usize;
            if buf.len() >= total {
                let (_, msg) = RuntimeControlMessage::decode_frame(&buf[..total]).unwrap();
                buf.drain(..total);
                return Some(Some(msg));
            }
        }
        let mut chunk = [0u8; 4096];
        match s.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Some(None);
            }
            Err(_) => return None,
        }
    }
}

fn warden() {
    let args: Vec<String> = env::args().collect();
    let sock = arg_after(&args, "--control-socket");
    let journal = arg_after(&args, "--exit-journal");
    let deadline = Instant::now() + Duration::from_secs(600);
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    let (mut conn, _) = listener.accept().unwrap();
    conn.set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let mut buf = Vec::new();
    let start = loop {
        match read_warden_msg(&mut conn, &mut buf) {
            Some(Some(RuntimeControlMessage::StartColdBoot(s))) => break s,
            Some(_) if Instant::now() < deadline => {}
            _ => return,
        }
    };
    conn.write_all(&RuntimeControlMessage::Ready.encode_frame(1).unwrap())
        .unwrap();
    let mode = if start.job_id.sequence % 2 == 0 {
        "bulk"
    } else {
        "echo"
    };
    let guest = thread::spawn(move || run_guest(mode, std::io::stdin(), std::io::stdout()));
    while Instant::now() < deadline && !guest.is_finished() {
        match read_warden_msg(&mut conn, &mut buf) {
            Some(Some(RuntimeControlMessage::Terminate(_))) | None => break,
            Some(_) => {}
        }
    }
    let rec = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: start.job_id,
        reason: ExitReason::Exited,
        worker_id: start.worker_id,
        epoch: start.epoch,
        attempt: start.attempt,
        exit_code: 0,
        exited_at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let tmp = journal.with_extension("tmp");
    fs::write(&tmp, rec.encode().unwrap()).unwrap();
    fs::rename(&tmp, &journal).unwrap();
    let _ = conn.write_all(&RuntimeControlMessage::Exited(rec).encode_frame(2).unwrap());
    std::process::exit(0);
}

// ---------------------------------------------------------------------------
// Real worker under a fake control plane, real API on an embedded log.
// ---------------------------------------------------------------------------

struct Stack {
    dir: PathBuf,
    worker: Child,
    cp: std::sync::Mutex<TcpStream>,
    api: ApiServer,
    log: SharedShardLog,
}

fn read_msg(s: &mut TcpStream) -> (u64, WorkerMessage) {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    s.read_exact(&mut hdr).unwrap();
    let h = FrameHeader::decode(&hdr).unwrap();
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    s.read_exact(&mut full[FrameHeader::WIRE_LEN..]).unwrap();
    let (h, msg) = WorkerMessage::decode_frame(&full).unwrap();
    (h.correlation_id, msg)
}

impl Stack {
    fn start() -> Self {
        let dir = env::temp_dir().join(format!("rvisor-console-bench-{}", std::process::id()));
        fs::create_dir_all(dir.join("blobs")).unwrap();
        fs::create_dir_all(dir.join("journal")).unwrap();
        let cp = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_file = dir.join("worker.addr");
        let worker = Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .env("RVISOR_CONSOLE_BENCH_ROLE", "warden")
            .arg("--control-plane")
            .arg(cp.local_addr().unwrap().to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(dir.join("blobs"))
            .arg("--journal-dir")
            .arg(dir.join("journal"))
            .arg("--warden-bin")
            .arg(env::current_exe().unwrap())
            .arg("--addr-file")
            .arg(&addr_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let (mut conn, _) = cp.accept().unwrap();
        conn.set_read_timeout(Some(WAIT)).unwrap();
        let (corr, _) = read_msg(&mut conn);
        conn.write_all(
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 11,
                lease_term: LEASE,
                lease_duration_ms: 3_600_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x24; 32],
                telemetry_interval_ms: 1000,
            })
            .encode_frame(corr)
            .unwrap(),
        )
        .unwrap();
        let deadline = Instant::now() + WAIT;
        let listen: SocketAddr = loop {
            if let Ok(s) = fs::read_to_string(&addr_file)
                && let Ok(a) = s.trim().parse()
            {
                break a;
            }
            assert!(Instant::now() < deadline, "worker wrote no addr file");
            thread::sleep(Duration::from_millis(10));
        };
        let log = SharedShardLog::new(ShardLog::in_memory(0, LEADER));
        log.register_worker(WorkerSummary {
            worker_id: 11,
            identity: "bench".into(),
            spiffe_uri: String::new(),
            listen_addr: listen.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LEASE,
            total_cpu_millis: 8000,
            free_cpu_millis: 8000,
            total_memory_mib: 8192,
            free_memory_mib: 8192,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });
        let api = ApiServer::start(ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        ))
        .unwrap();
        Self {
            dir,
            worker,
            cp: std::sync::Mutex::new(conn),
            api,
            log,
        }
    }

    fn next(&self) -> WorkerMessage {
        let mut cp = self.cp.lock().unwrap();
        loop {
            let (_, msg) = read_msg(&mut cp);
            if !matches!(
                msg,
                WorkerMessage::TelemetryBatch(_) | WorkerMessage::LeaseRenewRequest(_)
            ) {
                return msg;
            }
        }
    }

    fn create(&self, echo: bool) -> JobId {
        let mut s = TcpStream::connect(self.api.local_addr()).unwrap();
        s.write_all(b"POST /v1/sandboxes HTTP/1.1\r\nHost: b\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        let mut body = String::new();
        s.read_to_string(&mut body).unwrap();
        let seq: u64 = body
            .lines()
            .find_map(|l| l.strip_prefix("job_id=0:"))
            .expect("job_id")
            .parse()
            .unwrap();
        assert_eq!(seq % 2 == 1, echo, "echo and bulk jobs alternate");
        let job = JobId::new(0, seq);
        let mut request_id = [0u8; 16];
        request_id[..8].copy_from_slice(&seq.to_le_bytes());
        let item = SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id,
            job_id: job,
            attempt: Attempt(1),
            epoch: EPOCH,
            source: SpawnSource::ColdBoot {
                spec: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                    [0xAA; 32],
                ),
            },
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Warden,
            limits: JobLimits {
                cpu_millis: 10,
                memory_mib: 1,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        };
        self.cp
            .lock()
            .unwrap()
            .write_all(
                &WorkerMessage::SpawnBatch(SpawnBatch {
                    leader_term: LEADER,
                    lease_term: LEASE,
                    items: vec![item],
                })
                .encode_frame(seq)
                .unwrap(),
            )
            .unwrap();
        loop {
            if let WorkerMessage::SpawnReadyEvent(_) = self.next() {
                break;
            }
        }
        self.log
            .append_placement(
                LEADER,
                PlacementRecord::assigned(job, 11, Attempt(1), EPOCH, 0, 0, 1_000),
            )
            .unwrap();
        job
    }

    fn attach(&self, job: JobId) -> Stream {
        let mut s = TcpStream::connect(self.api.local_addr()).unwrap();
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        write!(
            s,
            "GET /v1/sandboxes/{job}/attach HTTP/1.1\r\nHost: b\r\nConnection: Upgrade\r\nUpgrade: rvisor-console/1\r\n\r\n"
        )
        .unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        assert!(
            head.starts_with(b"HTTP/1.1 101"),
            "{}",
            String::from_utf8_lossy(&head)
        );
        Stream {
            s,
            buf: Vec::new(),
            output: Vec::new(),
        }
    }

    fn terminate(&self, job: JobId) {
        let mut s = TcpStream::connect(self.api.local_addr()).unwrap();
        write!(
            s,
            "POST /v1/sandboxes/{job}/terminate HTTP/1.1\r\nHost: b\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap();
        let mut body = String::new();
        let _ = s.read_to_string(&mut body);
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        let _ = self.worker.kill();
        let _ = self.worker.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Stream {
    s: TcpStream,
    buf: Vec<u8>,
    output: Vec<u8>,
}

impl Stream {
    fn frame(&mut self) -> Option<(u8, Vec<u8>)> {
        loop {
            if self.buf.len() >= 5 {
                let len = u32::from_le_bytes(self.buf[1..5].try_into().unwrap()) as usize;
                if self.buf.len() >= 5 + len {
                    let ty = self.buf[0];
                    let payload = self.buf[5..5 + len].to_vec();
                    self.buf.drain(..5 + len);
                    return Some((ty, payload));
                }
            }
            let mut chunk = [0u8; 256 * 1024];
            match self.s.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => panic!("console read: {e}"),
            }
        }
    }

    fn until_output(&mut self, want: &[u8]) {
        while !self.output.ends_with(want) {
            match self.frame().expect("stream ended") {
                (CONSOLE_OUTPUT, b) => self.output.extend_from_slice(&b),
                (CONSOLE_START, _) => {}
                other => panic!("unexpected frame {}", other.0),
            }
        }
    }

    fn round_trip(&mut self, key: u8) -> Duration {
        let mut frame = Vec::with_capacity(6);
        put_console_frame(&mut frame, CONSOLE_STDIN, &[key]);
        let t0 = Instant::now();
        self.s.write_all(&frame).unwrap();
        self.output.clear();
        self.until_output(&[key]);
        t0.elapsed()
    }

    fn bulk(&mut self) -> (usize, usize, Duration) {
        self.until_output(b"$ ");
        let mut frame = Vec::new();
        put_console_frame(&mut frame, CONSOLE_STDIN, b"g");
        let t0 = Instant::now();
        self.s.write_all(&frame).unwrap();
        let (mut bytes, mut starts, mut last) = (0, 0, t0);
        loop {
            match self.frame() {
                Some((CONSOLE_OUTPUT, b)) => {
                    bytes += b.len();
                    last = Instant::now();
                }
                Some((CONSOLE_START, _)) => starts += 1,
                Some((CONSOLE_EXIT, _)) | None => break,
                Some(_) => {}
            }
        }
        (bytes, starts, last - t0)
    }
}

// ---------------------------------------------------------------------------
// Reader thread per job against one poll loop.
// ---------------------------------------------------------------------------

fn rss_kib() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))?
        .trim()
        .trim_end_matches(" kB")
        .parse()
        .ok()
}

fn per_job(before: Option<u64>, after: Option<u64>) -> String {
    match (before, after) {
        (Some(b), Some(a)) => format!(
            "{:.2} KiB per job (RSS {} -> {} KiB)",
            a.saturating_sub(b) as f64 / IDLE_CONSOLES as f64,
            b,
            a
        ),
        _ => "unavailable (no /proc/self/status)".into(),
    }
}

fn tcp_pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (server, _) = l.accept().unwrap();
    client.set_nodelay(true).unwrap();
    server.set_nodelay(true).unwrap();
    (client, server)
}

fn consoles() {
    let before = rss_kib();
    let mut idle = Vec::with_capacity(IDLE_CONSOLES);
    for _ in 0..IDLE_CONSOLES {
        let (mut r, w) = std::io::pipe().unwrap();
        let h = thread::spawn(move || {
            let mut b = [0u8; 4096];
            while matches!(r.read(&mut b), Ok(n) if n > 0) {}
        });
        idle.push((w, h));
    }
    thread::sleep(Duration::from_millis(200));
    println!("idle reader thread per job: {}", per_job(before, rss_kib()));
    let (mut guest_w, mut guest_r) = std::io::pipe().map(|(r, w)| (w, r)).unwrap();
    let (mut client, server) = tcp_pair();
    let relay = thread::spawn(move || {
        let mut server = server;
        let mut b = [0u8; 4096];
        loop {
            match guest_r.read(&mut b) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if server.write_all(&b[..n]).is_err() {
                        return;
                    }
                }
            }
        }
    });
    let mut samples = Vec::with_capacity(KEYSTROKES);
    let mut b = [0u8; 1];
    for i in 0..KEYSTROKES {
        let t0 = Instant::now();
        guest_w.write_all(&[i as u8]).unwrap();
        client.read_exact(&mut b).unwrap();
        samples.push(t0.elapsed());
    }
    report("wake guest->socket, reader thread per job", &mut samples);
    drop(guest_w);
    relay.join().unwrap();
    for (w, h) in idle {
        drop(w);
        h.join().unwrap();
    }

    let hub = ConsoleHub::start().unwrap();
    thread::sleep(Duration::from_millis(50));
    let before = rss_kib();
    let mut ends = Vec::with_capacity(IDLE_CONSOLES);
    for _ in 0..IDLE_CONSOLES {
        let (stdin_tx, stdin_rx) = mio::unix::pipe::new().unwrap();
        let (stdout_tx, stdout_rx) = mio::unix::pipe::new().unwrap();
        hub.bind(&Console::new(), stdin_tx, stdout_rx);
        ends.push((stdin_rx, stdout_tx));
    }
    thread::sleep(Duration::from_millis(200));
    println!(
        "idle console in one poll loop: {}",
        per_job(before, rss_kib())
    );
    let console = Console::new();
    let (stdin_tx, _stdin_rx) = mio::unix::pipe::new().unwrap();
    let (stdout_tx, stdout_rx) = mio::unix::pipe::new().unwrap();
    hub.bind(&console, stdin_tx, stdout_rx);
    let mut guest_w = std::fs::File::from(std::os::fd::OwnedFd::from(stdout_tx));
    let (client, server) = tcp_pair();
    assert!(hub.reserve(&console));
    hub.attach(&console, server, 0);
    let mut stream = Stream {
        s: client,
        buf: Vec::new(),
        output: Vec::new(),
    };
    let mut samples = Vec::with_capacity(KEYSTROKES);
    for i in 0..KEYSTROKES {
        let key = b'a' + (i % 26) as u8;
        let t0 = Instant::now();
        guest_w.write_all(&[key]).unwrap();
        stream.output.clear();
        stream.until_output(&[key]);
        samples.push(t0.elapsed());
    }
    report(
        "wake guest->socket, one poll loop (ring + frame)",
        &mut samples,
    );
    drop(stream);
    drop(ends);
    hub.shutdown();
}
