#![forbid(unsafe_code)]

//! Job consoles end to end: the real `rvisor-worker` binary with a stand-in warden whose
//! "guest" is a small loop over its stdin and stdout, driven over the worker's `--listen`
//! socket and through the real `rvisor-infra-api`.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::console::{
    CONSOLE_EXIT, CONSOLE_OUTPUT, CONSOLE_RESIZE, CONSOLE_START, CONSOLE_STDIN, CONSOLE_STDIN_EOF,
    parse_console_exit, put_console_frame,
};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ConsoleAttachRequest, ConsoleReadRequest,
    ConsoleStatus, ExitReason, ExitRecord, FrameHeader, HashAlgorithm, HostArch, JobId, JobLimits,
    JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, PlacementRecord,
    RECORD_VERSION, ReadyOutcome, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest,
    TerminateStatus, WardenControlMessage, WorkerMessage,
};

const LEADER: LeaderTerm = LeaderTerm(3);
const LEASE: LeaseTerm = LeaseTerm(5);
const EPOCH: PlacementEpoch = PlacementEpoch(1);
const WORKER_ID: u64 = 11;
const WAIT: Duration = Duration::from_secs(10);
const MIB: usize = 1 << 20;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(dir.join("blobs")).unwrap();
        fs::create_dir_all(dir.join("journal")).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ---------------------------------------------------------------------------
// Stand-in warden: speaks the control socket; its guest is a loop over stdio.
// The launcher discards the harness's own stdout and keeps the console
// pipe on fd 3, so the only bytes on the console are the guest's.
// ---------------------------------------------------------------------------

fn launcher(dir: &Path, mode: &str, bulk: usize) -> PathBuf {
    let path = dir.join(format!("warden-{mode}.sh"));
    let script = format!(
        "#!/bin/sh\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) export RVISOR_CONSOLE_WARDEN_SOCKET=\"$2\"; shift 2 ;;\n\
             --exit-journal) export RVISOR_CONSOLE_WARDEN_JOURNAL=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_CONSOLE_WARDEN_MODE={mode}\n\
         export RVISOR_CONSOLE_WARDEN_BULK={bulk}\n\
         exec 3>&1 1>/dev/null\n\
         exec \"{}\" --exact console_warden_helper --nocapture\n",
        std::env::current_exe().unwrap().display()
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn console_warden_helper() {
    let Ok(sock) = std::env::var("RVISOR_CONSOLE_WARDEN_SOCKET") else {
        return;
    };
    let journal = std::env::var("RVISOR_CONSOLE_WARDEN_JOURNAL").unwrap();
    let mode = std::env::var("RVISOR_CONSOLE_WARDEN_MODE").unwrap();
    let bulk: usize = std::env::var("RVISOR_CONSOLE_WARDEN_BULK")
        .unwrap()
        .parse()
        .unwrap();
    run_warden(Path::new(&sock), Path::new(&journal), &mode, bulk);
}

fn pattern(from: usize, len: usize) -> Vec<u8> {
    (from..from + len).map(|i| (i % 251) as u8).collect()
}

fn guest(mode: &str, bulk: usize, done: mpsc::Sender<i32>) {
    let mut out = OpenOptions::new().write(true).open("/dev/fd/3").unwrap();
    match mode {
        "echo" | "resize_v3" | "resize_v2" => {
            out.write_all(b"hello$ ").unwrap();
            let mut buf = [0u8; 4096];
            let mut stdin = std::io::stdin().lock();
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let _ = out.write_all(&buf[..n]);
                    }
                }
            }
            let _ = out.write_all(b"bye\n");
            let _ = done.send(7);
        }
        "bulk" => {
            let mut sent = 0;
            while sent < bulk {
                let n = (bulk - sent).min(64 * 1024);
                out.write_all(&pattern(sent, n)).unwrap();
                sent += n;
            }
            let _ = done.send(3);
        }
        "noread" => {
            let _ = out.write_all(b"ready\n");
        }
        "linger" => {
            let mut sleeper = Command::new("sleep")
                .arg("3")
                .stdin(Stdio::null())
                .stdout(out.try_clone().unwrap())
                .spawn()
                .unwrap();
            thread::spawn(move || sleeper.wait());
            let _ = out.write_all(b"spawned\n");
            let _ = done.send(0);
        }
        other => panic!("unknown warden mode {other}"),
    }
}

fn read_warden_msg(
    s: &mut UnixStream,
    buf: &mut Vec<u8>,
) -> Result<(FrameHeader, WardenControlMessage), bool> {
    loop {
        if buf.len() >= FrameHeader::WIRE_LEN {
            let hdr = FrameHeader::decode(&buf[..FrameHeader::WIRE_LEN]).unwrap();
            let total = FrameHeader::WIRE_LEN + hdr.payload_len as usize;
            if buf.len() >= total {
                let (hdr, msg) = WardenControlMessage::decode_frame(&buf[..total]).unwrap();
                buf.drain(..total);
                return Ok((hdr, msg));
            }
        }
        let mut chunk = [0u8; 4096];
        match s.read(&mut chunk) {
            Ok(0) => return Err(true),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(false);
            }
            Err(_) => return Err(true),
        }
    }
}

fn accept_until(listener: &UnixListener, deadline: Instant) -> UnixStream {
    loop {
        assert!(Instant::now() < deadline, "stand-in warden accept timeout");
        match listener.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false).unwrap();
                s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
                return s;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
            Err(e) => panic!("stand-in warden accept failed: {e}"),
        }
    }
}

fn run_warden(sock: &Path, journal: &Path, mode: &str, bulk: usize) {
    let deadline = Instant::now() + Duration::from_secs(25);
    let _ = fs::remove_file(sock);
    let listener = UnixListener::bind(sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut conn = accept_until(&listener, deadline);
    let mut buf = Vec::new();
    let start = loop {
        assert!(Instant::now() < deadline, "no StartColdBoot");
        match read_warden_msg(&mut conn, &mut buf) {
            Ok((_, WardenControlMessage::StartColdBoot(s))) => break s,
            Ok(_) | Err(false) => {}
            Err(true) => return,
        }
    };
    let _ = conn.write_all(&WardenControlMessage::Ready.encode_frame(1).unwrap());
    let (tx, rx) = mpsc::channel();
    let mode_owned = mode.to_owned();
    thread::spawn(move || guest(&mode_owned, bulk, tx));
    let resize_log = journal.with_extension("resize");
    let exit = |conn: &mut UnixStream, reason: ExitReason, code: i32| {
        let rec = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: start.job_id,
            reason,
            worker_id: start.worker_id,
            epoch: start.epoch,
            attempt: start.attempt,
            exit_code: code,
            exited_at_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let tmp = journal.with_extension("tmp");
        fs::write(&tmp, rec.encode().unwrap()).unwrap();
        fs::rename(&tmp, journal).unwrap();
        let _ = conn.write_all(&WardenControlMessage::Exited(rec).encode_frame(2).unwrap());
    };
    while Instant::now() < deadline {
        if let Ok(code) = rx.try_recv() {
            exit(&mut conn, ExitReason::Exited, code);
            return;
        }
        match read_warden_msg(&mut conn, &mut buf) {
            Ok((
                hdr,
                WardenControlMessage::Hello {
                    max_protocol_version,
                    ..
                },
            )) => {
                let negotiated = match mode {
                    "resize_v3" => max_protocol_version.min(PROTOCOL_VERSION),
                    "resize_v2" => max_protocol_version.min(2),
                    _ => continue,
                };
                let ack = WardenControlMessage::HelloAck {
                    negotiated_protocol_version: negotiated,
                };
                let _ = conn.write_all(
                    &ack.encode_frame_with_version(negotiated, hdr.correlation_id)
                        .unwrap(),
                );
            }
            Ok((hdr, WardenControlMessage::ConsoleResize { rows, cols })) => {
                assert!(
                    mode != "resize_v2",
                    "v2-negotiated warden must never receive ConsoleResize"
                );
                assert_eq!(hdr.version, rvisor_protocol::CONSOLE_PROTOCOL_VERSION);
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&resize_log)
                    .unwrap();
                writeln!(f, "{rows}x{cols}").unwrap();
            }
            Ok((_, WardenControlMessage::Terminate(_))) => {
                exit(&mut conn, ExitReason::Killed, -9);
                return;
            }
            Ok((_, WardenControlMessage::QueryStatus)) => {
                let msg = WardenControlMessage::Status(rvisor_protocol::WardenStatus::Running);
                let _ = conn.write_all(&msg.encode_frame(3).unwrap());
            }
            Ok((hdr, _)) => {
                if mode == "resize_v2" {
                    assert!(
                        hdr.version <= 2,
                        "v2-negotiated warden received unexpected v{} frame",
                        hdr.version
                    );
                }
            }
            Err(false) => {}
            Err(true) => {
                buf.clear();
                conn = accept_until(&listener, deadline);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Worker and fake control plane.
// ---------------------------------------------------------------------------

struct Worker {
    _child: ChildGuard,
    pid: u32,
    cp: TcpStream,
    listen: SocketAddr,
}

fn read_msg(s: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    s.read_exact(&mut hdr).ok()?;
    let h = FrameHeader::decode(&hdr).unwrap();
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    s.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    let (h, msg) = WorkerMessage::decode_frame(&full).unwrap();
    Some((h.correlation_id, msg))
}

fn send_msg(s: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    s.write_all(
        &msg.encode_frame_with_version(PROTOCOL_VERSION, corr)
            .unwrap(),
    )
    .unwrap();
}

fn start_worker(tmp: &TempDir, cp: &TcpListener, warden: &Path, extra: &[&str]) -> Worker {
    start_worker_at(tmp, cp, warden, extra, PROTOCOL_VERSION)
}

fn start_worker_at(
    tmp: &TempDir,
    cp: &TcpListener,
    warden: &Path,
    extra: &[&str],
    version: u16,
) -> Worker {
    static STARTS: AtomicU64 = AtomicU64::new(0);
    let addr_file = tmp.0.join(format!(
        "worker-{}.addr",
        STARTS.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_file(&addr_file);
    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
        .arg("--control-plane")
        .arg(cp.local_addr().unwrap().to_string())
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--blob-dir")
        .arg(tmp.0.join("blobs"))
        .arg("--journal-dir")
        .arg(tmp.0.join("journal"))
        .arg("--warden-bin")
        .arg(warden)
        .arg("--addr-file")
        .arg(&addr_file)
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let pid = child.id();
    let child = ChildGuard(child);
    cp.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + WAIT;
    let mut conn = loop {
        match cp.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("worker did not join: {e}"),
        }
    };
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(WAIT)).unwrap();
    let (corr, join) = read_msg(&mut conn).unwrap();
    let WorkerMessage::JoinRequest(_) = join else {
        panic!("expected JoinRequest, got {join:?}");
    };
    send_msg(
        &mut conn,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: version,
            worker_id: WORKER_ID,
            lease_term: LEASE,
            lease_duration_ms: 120_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x24; 32],
            telemetry_interval_ms: 500,
        }),
        corr,
    );
    let deadline = Instant::now() + WAIT;
    let listen = loop {
        if let Ok(s) = fs::read_to_string(&addr_file)
            && let Ok(a) = s.trim().parse()
        {
            break a;
        }
        assert!(Instant::now() < deadline, "no addr file");
        thread::sleep(Duration::from_millis(10));
    };
    Worker {
        _child: child,
        pid,
        cp: conn,
        listen,
    }
}

impl Worker {
    fn next(&mut self) -> WorkerMessage {
        loop {
            let (_, msg) = read_msg(&mut self.cp).expect("control-plane session ended");
            if !matches!(
                msg,
                WorkerMessage::TelemetryBatch(_) | WorkerMessage::LeaseRenewRequest(_)
            ) {
                return msg;
            }
        }
    }

    fn next_reply(&mut self) -> WorkerMessage {
        loop {
            match self.next() {
                WorkerMessage::ExitReport(_) => {}
                msg => return msg,
            }
        }
    }

    fn spawn(&mut self, job_id: JobId) {
        let mut request_id = [0u8; 16];
        request_id[..8].copy_from_slice(&job_id.sequence.to_le_bytes());
        request_id[8] = job_id.shard as u8;
        let item = SpawnItem {
            request_id,
            job_id,
            attempt: Attempt(1),
            epoch: EPOCH,
            source: SpawnSource::ColdBoot {
                spec: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                    [0xAA; 32],
                ),
            },
            mode: SpawnMode::Clone,
            limits: JobLimits {
                cpu_millis: 10,
                memory_mib: 1,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 1,
            environment_id: 0,
            mesh_ids: [0; 4],
        };
        send_msg(
            &mut self.cp,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LEADER,
                lease_term: LEASE,
                items: vec![item],
            }),
            job_id.sequence,
        );
        match self.next_reply() {
            WorkerMessage::SpawnAdmitReply(r) => assert_eq!(r.decision, AdmitDecision::Admitted),
            other => panic!("expected SpawnAdmitReply, got {other:?}"),
        }
        match self.next_reply() {
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }), "{ev:?}")
            }
            other => panic!("expected SpawnReadyEvent, got {other:?}"),
        }
    }

    fn wait_exit(&mut self, job_id: JobId) -> ExitRecord {
        loop {
            if let WorkerMessage::ExitReport(rep) = self.next()
                && rep.record.job_id == job_id
            {
                send_msg(
                    &mut self.cp,
                    &WorkerMessage::ExitAck {
                        job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    },
                    0,
                );
                return rep.record;
            }
        }
    }

    fn rpc(&self, msg: WorkerMessage) -> (TcpStream, WorkerMessage) {
        let mut s = TcpStream::connect(self.listen).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        s.set_write_timeout(Some(WAIT)).unwrap();
        send_msg(&mut s, &msg, 9);
        let (corr, reply) = read_msg(&mut s).expect("worker closed without reply");
        assert_eq!(corr, 9);
        (s, reply)
    }

    fn attach_with(
        &self,
        job_id: JobId,
        offset: u64,
        leader: LeaderTerm,
    ) -> Result<Stream, ConsoleStatus> {
        let (s, reply) = self.rpc(WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
            leader_term: leader,
            lease_term: LEASE,
            job_id,
            epoch: EPOCH,
            offset,
            auth: [0; 32],
        }));
        match reply {
            WorkerMessage::ConsoleAttachResponse(r) if r.status == ConsoleStatus::Ok => {
                Ok(Stream { s, buf: Vec::new() })
            }
            WorkerMessage::ConsoleAttachResponse(r) => Err(r.status),
            other => panic!("expected ConsoleAttachResponse, got {other:?}"),
        }
    }

    fn attach(&self, job_id: JobId, offset: u64) -> Stream {
        self.attach_with(job_id, offset, LEADER).expect("attach")
    }

    fn read_output(
        &self,
        job_id: JobId,
        offset: u64,
        lease: LeaseTerm,
        epoch: PlacementEpoch,
    ) -> (ConsoleStatus, u64, Vec<u8>) {
        match self
            .rpc(WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
                leader_term: LEADER,
                lease_term: lease,
                job_id,
                epoch,
                offset,
                max_len: 4 * MIB as u32,
                auth: [0; 32],
            }))
            .1
        {
            WorkerMessage::ConsoleReadResponse(r) => (r.status, r.offset, r.data),
            other => panic!("expected ConsoleReadResponse, got {other:?}"),
        }
    }

    fn open_fds(&self) -> usize {
        fs::read_dir(format!("/proc/{}/fd", self.pid))
            .unwrap()
            .count()
    }
}

// ---------------------------------------------------------------------------
// Console stream client.
// ---------------------------------------------------------------------------

struct Stream {
    s: TcpStream,
    buf: Vec<u8>,
}

#[derive(Debug, PartialEq)]
enum Frame {
    Start(u64),
    Output(Vec<u8>),
    Exit(ExitReason, i32),
    Other(u8),
}

#[derive(Default, Debug)]
struct Seen {
    starts: Vec<u64>,
    output: Vec<u8>,
    exit: Option<(ExitReason, i32)>,
    after_exit: usize,
}

impl Stream {
    fn send(&mut self, ty: u8, payload: &[u8]) {
        let mut out = Vec::new();
        put_console_frame(&mut out, ty, payload);
        self.s.write_all(&out).unwrap();
    }

    fn frame(&mut self) -> Option<Frame> {
        loop {
            if self.buf.len() >= 5 {
                let len = u32::from_le_bytes(self.buf[1..5].try_into().unwrap()) as usize;
                if self.buf.len() >= 5 + len {
                    let ty = self.buf[0];
                    let payload: Vec<u8> = self.buf[5..5 + len].to_vec();
                    self.buf.drain(..5 + len);
                    return Some(match ty {
                        CONSOLE_START => {
                            Frame::Start(u64::from_le_bytes(payload.as_slice().try_into().unwrap()))
                        }
                        CONSOLE_OUTPUT => Frame::Output(payload),
                        CONSOLE_EXIT => {
                            let (r, c) = parse_console_exit(&payload).unwrap();
                            Frame::Exit(r, c)
                        }
                        other => Frame::Other(other),
                    });
                }
            }
            let mut chunk = [0u8; 65536];
            match self.s.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => panic!("console read failed: {e}"),
            }
        }
    }

    fn read_into(&mut self, seen: &mut Seen) -> bool {
        match self.frame() {
            None => false,
            Some(f) => {
                if seen.exit.is_some() {
                    seen.after_exit += 1;
                }
                match f {
                    Frame::Start(o) => seen.starts.push(o),
                    Frame::Output(b) => seen.output.extend_from_slice(&b),
                    Frame::Exit(r, c) => seen.exit = Some((r, c)),
                    Frame::Other(t) => panic!("unexpected frame type {t}"),
                }
                true
            }
        }
    }

    fn until_output(&mut self, seen: &mut Seen, want: &[u8]) {
        while !seen.output.ends_with(want) {
            assert!(
                self.read_into(seen),
                "stream ended before {want:?}: {seen:?}"
            );
        }
    }

    fn drain_all(&mut self) -> Seen {
        let mut seen = Seen::default();
        while self.read_into(&mut seen) {}
        seen
    }
}

fn setup(prefix: &str, mode: &str, bulk: usize, extra: &[&str]) -> (TempDir, TcpListener, Worker) {
    let tmp = TempDir::new(prefix);
    let warden = launcher(&tmp.0, mode, bulk);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let worker = start_worker(&tmp, &cp, &warden, extra);
    (tmp, cp, worker)
}

// ---------------------------------------------------------------------------
// Worker console behaviour.
// ---------------------------------------------------------------------------

#[test]
fn replay_echo_eof_and_exit_after_the_last_byte() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-echo", "echo", 0, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);

    let mut c = w.attach(job, 0);
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"hello$ ");
    assert_eq!(seen.starts, [0]);
    assert_eq!(seen.output, b"hello$ ");

    c.send(CONSOLE_STDIN, b"abc\n");
    c.until_output(&mut seen, b"abc\n");
    c.send(99, b"unknown frames are skipped");
    c.send(CONSOLE_RESIZE, &[24, 0, 80, 0]);
    c.send(CONSOLE_STDIN, b"x");
    c.until_output(&mut seen, b"x");

    let mut second = w.attach(job, 3);
    let mut seen2 = Seen::default();
    second.until_output(&mut seen2, b"x");
    assert_eq!(seen2.starts, [3]);
    assert_eq!(seen2.output, b"lo$ abc\nx");

    c.send(CONSOLE_STDIN_EOF, &[]);
    c.send(CONSOLE_STDIN, b"after eof is dropped");
    let rest = c.drain_all();
    seen.output.extend_from_slice(&rest.output);
    assert_eq!(seen.output, b"hello$ abc\nxbye\n");
    assert_eq!(rest.exit, Some((ExitReason::Exited, 7)));
    assert_eq!(rest.after_exit, 0);
    assert_eq!(second.drain_all().exit, Some((ExitReason::Exited, 7)));

    let rec = w.wait_exit(job);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 7));

    let all = b"hello$ abc\nxbye\n".to_vec();
    assert_eq!(
        w.read_output(job, 0, LEASE, EPOCH),
        (ConsoleStatus::Ok, 0, all.clone())
    );
    assert_eq!(
        w.read_output(job, 11, LEASE, EPOCH),
        (ConsoleStatus::Ok, 11, all[11..].to_vec())
    );
    assert_eq!(
        w.read_output(job, 1000, LEASE, EPOCH),
        (ConsoleStatus::Ok, all.len() as u64, Vec::new())
    );
    let late = w.attach(job, 0).drain_all();
    assert_eq!(
        (late.starts, late.output, late.exit),
        (vec![0], all, Some((ExitReason::Exited, 7)))
    );

    let not_found = (ConsoleStatus::NotFound, 0, Vec::new());
    assert_eq!(w.read_output(job, 0, LeaseTerm(4), EPOCH), not_found);
    assert_eq!(w.read_output(job, 0, LEASE, PlacementEpoch(9)), not_found);
    assert_eq!(w.read_output(JobId::new(1, 77), 0, LEASE, EPOCH), not_found);
    assert_eq!(
        w.attach_with(job, 0, LeaderTerm(2)).err(),
        Some(ConsoleStatus::NotFound)
    );
}

#[test]
fn a_worker_on_a_version_2_session_closes_console_requests_without_a_reply() {
    let tmp = TempDir::new("rvisor-console-v2");
    let warden = launcher(&tmp.0, "noread", 0);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let w = start_worker_at(&tmp, &cp, &warden, &[], 2);
    for msg in [
        WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: JobId::new(1, 1),
            epoch: EPOCH,
            offset: 0,
            auth: [0; 32],
        }),
        WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: JobId::new(1, 1),
            epoch: EPOCH,
            offset: 0,
            max_len: 1,
            auth: [0; 32],
        }),
    ] {
        let mut s = TcpStream::connect(w.listen).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        send_msg(&mut s, &msg, 1);
        let mut b = [0u8; 1];
        assert_eq!(
            s.read(&mut b).unwrap(),
            0,
            "expected end of stream, no reply"
        );
    }
}

#[test]
fn attach_never_advances_the_leader_term() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-term", "noread", 0, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);
    let mut c = w
        .attach_with(job, 0, LeaderTerm(1_000))
        .expect("higher term attaches");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"ready\n");
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered),
        "{reply:?}"
    );
    assert_eq!(c.drain_all().exit, Some((ExitReason::Killed, -9)));
    w.wait_exit(job);
}

#[test]
fn attach_behind_the_ring_starts_at_the_oldest_byte_kept() {
    let bulk = 3 * MIB + 12_345;
    let (_tmp, _cp, mut w) = setup("rvisor-console-ring", "bulk", bulk, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);
    w.wait_exit(job);
    let first = (bulk - MIB) as u64;
    let seen = w.attach(job, 5).drain_all();
    assert_eq!(seen.starts, [first]);
    assert!(seen.output == pattern(first as usize, MIB), "ring content");
    assert_eq!(seen.exit, Some((ExitReason::Exited, 3)));
    let (status, offset, data) = w.read_output(job, 0, LEASE, EPOCH);
    assert_eq!(
        (status, offset, data.len()),
        (ConsoleStatus::Ok, first, MIB)
    );
}

#[test]
fn a_client_that_stops_reading_blocks_neither_the_guest_nor_the_worker() {
    let bulk = 16 * MIB;
    let tmp = TempDir::new("rvisor-console-slow");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let bulk_warden = launcher(&tmp.0, "bulk", bulk);
    let mut w = start_worker(&tmp, &cp, &bulk_warden, &[]);
    let job = JobId::new(1, 1);

    w.spawn(job);
    let mut stalled = w.attach(job, 0);
    stalled.s.set_read_timeout(Some(WAIT)).unwrap();
    let t0 = Instant::now();
    let rec = w.wait_exit(job);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 3));
    assert!(
        t0.elapsed() < WAIT,
        "guest was held up by a client that does not read"
    );

    let seen = stalled.drain_all();
    assert_eq!(seen.exit, Some((ExitReason::Exited, 3)));
    assert!(
        seen.starts.len() >= 2,
        "a client that fell behind is told: {:?}",
        seen.starts
    );
    let tail = (bulk - MIB) as u64;
    assert!(seen.starts.last().copied().unwrap() <= tail);
    assert!(seen.output.ends_with(&pattern(bulk - 4096, 4096)));
}

#[test]
fn stdin_to_a_guest_that_does_not_read_is_bounded() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-flood", "noread", 0, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);
    let mut flood = w.attach(job, 0);
    let mut seen = Seen::default();
    flood.until_output(&mut seen, b"ready\n");
    let mut writer = flood.s.try_clone().unwrap();
    writer
        .set_write_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let flooder = thread::spawn(move || {
        let mut frame = Vec::new();
        put_console_frame(&mut frame, CONSOLE_STDIN, &[b'y'; 65536]);
        let mut sent = 0usize;
        while sent < 256 * MIB && writer.write_all(&frame).is_ok() {
            sent += frame.len();
        }
        sent
    });
    let sent = flooder.join().unwrap();
    assert!(sent < 64 * MIB, "worker buffered {sent} bytes of stdin");

    let t0 = Instant::now();
    let (status, _, data) = w.read_output(job, 0, LEASE, EPOCH);
    assert_eq!(
        (status, data.as_slice()),
        (ConsoleStatus::Ok, &b"ready\n"[..])
    );
    let mut other = w.attach(job, 6);
    assert!(t0.elapsed() < Duration::from_secs(2));
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
    );
    assert_eq!(other.drain_all().exit, Some((ExitReason::Killed, -9)));
    w.wait_exit(job);
}

#[test]
fn exit_is_not_held_by_a_descendant_that_keeps_stdout_open() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-linger", "linger", 0, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);
    let mut c = w.attach(job, 0);
    let t0 = Instant::now();
    let seen = c.drain_all();
    assert_eq!(seen.output, b"spawned\n");
    assert_eq!(seen.exit, Some((ExitReason::Exited, 0)));
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    w.wait_exit(job);
}

#[test]
fn prestarted_wardens_carry_their_console_to_the_job() {
    let (_tmp, _cp, mut w) = setup(
        "rvisor-console-pool",
        "echo",
        0,
        &["--warden-pool-size", "2"],
    );
    thread::sleep(Duration::from_millis(300));
    for seq in 1..=3 {
        let job = JobId::new(1, seq);
        w.spawn(job);
        let mut c = w.attach(job, 0);
        let mut seen = Seen::default();
        c.until_output(&mut seen, b"hello$ ");
        c.send(CONSOLE_STDIN, format!("job {seq}\n").as_bytes());
        c.send(CONSOLE_STDIN_EOF, &[]);
        let rest = c.drain_all();
        seen.output.extend_from_slice(&rest.output);
        assert_eq!(seen.output, format!("hello$ job {seq}\nbye\n").as_bytes());
        assert_eq!(rest.exit, Some((ExitReason::Exited, 7)));
        w.wait_exit(job);
    }
}

#[test]
fn a_restarted_worker_has_no_console_for_the_wardens_it_reattaches() {
    let tmp = TempDir::new("rvisor-console-restart");
    let warden = launcher(&tmp.0, "noread", 0);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w1 = start_worker(&tmp, &cp, &warden, &[]);
    let job = JobId::new(1, 1);
    w1.spawn(job);
    let mut seen = Seen::default();
    w1.attach(job, 0).until_output(&mut seen, b"ready\n");
    drop(w1);

    let mut w2 = start_worker(&tmp, &cp, &warden, &[]);
    let deadline = Instant::now() + WAIT;
    loop {
        match w2.attach_with(job, 0, LEADER) {
            Err(ConsoleStatus::NoConsole) => break,
            Err(ConsoleStatus::NotFound) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20))
            }
            other => panic!("expected NoConsole, got {:?}", other.err()),
        }
    }
    assert_eq!(
        w2.read_output(job, 0, LEASE, EPOCH).0,
        ConsoleStatus::NoConsole
    );
    let (_, reply) = w2.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
    );
    w2.wait_exit(job);
    assert_eq!(
        w2.read_output(job, 0, LEASE, EPOCH).0,
        ConsoleStatus::NoConsole
    );
}

#[test]
fn inherit_warden_stdout_keeps_working_without_a_console() {
    let (_tmp, _cp, mut w) = setup(
        "rvisor-console-inherit",
        "noread",
        0,
        &["--inherit-warden-stdout"],
    );
    let job = JobId::new(1, 1);
    w.spawn(job);
    assert_eq!(
        w.attach_with(job, 0, LEADER).err(),
        Some(ConsoleStatus::NoConsole)
    );
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(matches!(reply, WorkerMessage::TerminateResponse(_)));
    w.wait_exit(job);
}

#[cfg(target_os = "linux")]
#[test]
fn no_descriptor_leak_over_spawn_attach_exit_cycles() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-fds", "echo", 0, &[]);
    let cycle = |w: &mut Worker, seq: u64| {
        let job = JobId::new(1, seq);
        w.spawn(job);
        let mut c = w.attach(job, 0);
        c.send(CONSOLE_STDIN_EOF, &[]);
        assert_eq!(c.drain_all().exit, Some((ExitReason::Exited, 7)));
        w.wait_exit(job);
    };
    cycle(&mut w, 1);
    thread::sleep(Duration::from_millis(300));
    let before = w.open_fds();
    for seq in 2..=201 {
        cycle(&mut w, seq);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut after = w.open_fds();
    while after > before && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
        after = w.open_fds();
    }
    assert!(
        after <= before,
        "worker fds grew from {before} to {after} over 200 jobs"
    );
}

// ---------------------------------------------------------------------------
// Through the real API.
// ---------------------------------------------------------------------------

struct ApiStack {
    api: ApiServer,
    log: SharedShardLog,
    k1: String,
    k2: String,
}

fn api_stack(w: &Worker) -> ApiStack {
    api_stack_with_key(w, None)
}

fn api_stack_with_key(w: &Worker, peer_key: Option<&[u8]>) -> ApiStack {
    api_stack_on(
        w,
        SharedShardLog::new(ShardLog::in_memory(0, LEADER)),
        peer_key,
    )
}

fn api_stack_on(w: &Worker, log: SharedShardLog, peer_key: Option<&[u8]>) -> ApiStack {
    log.register_worker(WorkerSummary {
        worker_id: WORKER_ID,
        identity: "w".into(),
        listen_addr: w.listen.to_string(),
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
    let tenants = TenantRegistry::new();
    for (id, name) in [(1, "t1"), (2, "t2")] {
        tenants
            .create_tenant(TenantRecord::new(id, name, TenantQuotaMode::HomeShard))
            .unwrap();
    }
    let k1 = tenants.issue_api_key(1, "k1").unwrap().plaintext_key;
    let k2 = tenants.issue_api_key(2, "k2").unwrap().plaintext_key;
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_tenants(tenants)
        .with_peer_key(peer_key.map(<[u8]>::to_vec)),
    )
    .unwrap();
    ApiStack { api, log, k1, k2 }
}

struct Http {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Http {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_head(s: &mut TcpStream) -> (u16, Vec<(String, String)>) {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(s.read(&mut b).unwrap(), 1, "EOF in head");
        head.push(b[0]);
    }
    let text = String::from_utf8(head).unwrap();
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    (status, headers)
}

fn http(api: SocketAddr, method: &str, path: &str, key: &str) -> Http {
    let mut s = TcpStream::connect(api).unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer {key}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    let (status, headers) = read_head(&mut s);
    let mut body = Vec::new();
    s.read_to_end(&mut body).unwrap();
    Http {
        status,
        headers,
        body,
    }
}

fn api_attach(
    api: SocketAddr,
    job: JobId,
    query: &str,
    key: &str,
    early: &[u8],
) -> Result<Stream, u16> {
    let mut s = TcpStream::connect(api).unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    let mut req = format!(
        "GET /v1/sandboxes/{}:{}/attach{query} HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer {key}\r\nConnection: Upgrade\r\nUpgrade: rvisor-console/1\r\n\r\n",
        job.shard, job.sequence
    )
    .into_bytes();
    req.extend_from_slice(early);
    s.write_all(&req).unwrap();
    match read_head(&mut s) {
        (101, _) => Ok(Stream { s, buf: Vec::new() }),
        (status, _) => Err(status),
    }
}

fn api_create(stack: &ApiStack, w: &mut Worker, key: &str) -> JobId {
    let c = http(stack.api.local_addr(), "POST", "/v1/sandboxes", key);
    assert_eq!(c.status, 201, "{}", String::from_utf8_lossy(&c.body));
    let seq: u64 = String::from_utf8_lossy(&c.body)
        .lines()
        .find_map(|l| l.strip_prefix("job_id=0:").map(str::to_owned))
        .unwrap()
        .parse()
        .unwrap();
    let job = JobId::new(0, seq);
    w.spawn(job);
    stack
        .log
        .append_placement(
            LEADER,
            PlacementRecord::assigned(job, WORKER_ID, Attempt(1), EPOCH, 0, 0, 1_000),
        )
        .unwrap();
    job
}

#[test]
fn api_attach_and_output_through_the_real_worker() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-api", "echo", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);
    let path = |route: &str| format!("/v1/sandboxes/0:{}/{route}", job.sequence);

    let mut early = Vec::new();
    put_console_frame(&mut early, CONSOLE_STDIN, b"early\n");
    let mut c = api_attach(api, job, "?offset=0", &stack.k1, &early).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"early\n");
    assert_eq!(seen.starts, [0]);
    assert_eq!(seen.output, b"hello$ early\n");

    let out = http(
        api,
        "GET",
        &format!("{}?offset=6", path("output")),
        &stack.k1,
    );
    assert_eq!(out.status, 200);
    assert_eq!(out.header("content-type"), Some("application/octet-stream"));
    assert_eq!(out.header("x-rvisor-output-offset"), Some("6"));
    assert_eq!(out.header("x-rvisor-output-next"), Some("13"));
    assert_eq!(out.body, b" early\n");

    let foreign = http(
        api,
        "GET",
        &format!("/v1/sandboxes/0:{}", job.sequence),
        &stack.k2,
    );
    assert_eq!(foreign.status, 404);
    let r = http(api, "GET", &path("output"), &stack.k2);
    assert_eq!((r.status, &r.body), (404, &foreign.body));
    assert_eq!(api_attach(api, job, "", &stack.k2, &[]).err(), Some(404));
    let unknown = http(api, "GET", "/v1/sandboxes/0:999/output", &stack.k1);
    assert_eq!(unknown.status, 404);

    c.send(CONSOLE_STDIN_EOF, &[]);
    let rest = c.drain_all();
    assert_eq!(rest.output, b"bye\n");
    assert_eq!(rest.exit, Some((ExitReason::Exited, 7)));
    assert_eq!(rest.after_exit, 0);
    w.wait_exit(job);

    let all = http(api, "GET", &path("output"), &stack.k1);
    assert_eq!(all.status, 200);
    assert_eq!(all.body, b"hello$ early\nbye\n");
    assert_eq!(all.header("x-rvisor-output-offset"), Some("0"));
    assert_eq!(all.header("x-rvisor-output-next"), Some("17"));
    let replay = api_attach(api, job, "", &stack.k1, &[])
        .expect("attach after exit")
        .drain_all();
    assert_eq!(replay.output, b"hello$ early\nbye\n");
    assert_eq!(replay.exit, Some((ExitReason::Exited, 7)));
}

#[test]
fn api_kill_on_close_terminates_through_the_real_worker() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-kill", "noread", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();

    let kept = api_create(&stack, &mut w, &stack.k1);
    let mut c = api_attach(api, kept, "?kill_on_close=0", &stack.k1, &[]).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"ready\n");
    drop(c);

    let killed = api_create(&stack, &mut w, &stack.k1);
    let mut c = api_attach(api, killed, "?kill_on_close=1", &stack.k1, &[]).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"ready\n");
    drop(c);
    let rec = w.wait_exit(killed);
    assert_eq!(rec.reason, ExitReason::Killed);

    let r = http(
        api,
        "GET",
        &format!("/v1/sandboxes/0:{}/output", kept.sequence),
        &stack.k1,
    );
    assert_eq!((r.status, r.body.as_slice()), (200, &b"ready\n"[..]));
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: kept,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
    );
    w.wait_exit(kept);
}

// ---------------------------------------------------------------------------
// Peer authentication, a client that vanishes mid-paste, a busy worker.
// ---------------------------------------------------------------------------

const PEER_KEY: &[u8] = b"console-test-peer-key";

fn signed(key: &[u8], mut msg: WorkerMessage) -> WorkerMessage {
    let input = msg.peer_auth_input().unwrap();
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), &input);
    assert!(msg.set_peer_auth(tag.as_ref().try_into().unwrap()));
    msg
}

fn attach_msg(job_id: JobId, lease: LeaseTerm, epoch: PlacementEpoch) -> WorkerMessage {
    WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
        leader_term: LeaderTerm(u64::MAX),
        lease_term: lease,
        job_id,
        epoch,
        offset: 0,
        auth: [0; 32],
    })
}

fn status_of(reply: &WorkerMessage) -> ConsoleStatus {
    match reply {
        WorkerMessage::ConsoleAttachResponse(r) => r.status,
        WorkerMessage::ConsoleReadResponse(r) => r.status,
        other => panic!("expected a console reply, got {other:?}"),
    }
}

fn keyed_setup(prefix: &str, mode: &str) -> (TempDir, TcpListener, Worker) {
    let tmp = TempDir::new(prefix);
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, [PEER_KEY, b"\n"].concat()).unwrap();
    let warden = launcher(&tmp.0, mode, 0);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let w = start_worker(
        &tmp,
        &cp,
        &warden,
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    (tmp, cp, w)
}

#[test]
fn guessing_counters_without_the_peer_key_gets_nothing() {
    let (_tmp, _cp, mut w) = keyed_setup("rvisor-console-probe", "echo");
    let job = JobId::new(1, 3);
    for seq in 1..=3 {
        w.spawn(JobId::new(1, seq));
    }
    let mut tries = 0;
    for lease in 1..=8 {
        for epoch in 0..=3 {
            for seq in 0..=4 {
                let id = JobId::new(1, seq);
                let read = WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
                    leader_term: LeaderTerm(u64::MAX),
                    lease_term: LeaseTerm(lease),
                    job_id: id,
                    epoch: PlacementEpoch(epoch),
                    offset: 0,
                    max_len: 1 << 20,
                    auth: [0; 32],
                });
                for msg in [
                    attach_msg(id, LeaseTerm(lease), PlacementEpoch(epoch)),
                    read,
                ] {
                    let (_, reply) = w.rpc(msg);
                    assert_eq!(status_of(&reply), ConsoleStatus::NotFound);
                    if let WorkerMessage::ConsoleReadResponse(r) = reply {
                        assert!(r.data.is_empty());
                    }
                    tries += 1;
                }
            }
        }
    }
    assert_eq!(tries, 320);

    let (_, reply) = w.rpc(signed(b"wrong-key", attach_msg(job, LEASE, EPOCH)));
    assert_eq!(status_of(&reply), ConsoleStatus::NotFound);
    let good = signed(PEER_KEY, attach_msg(job, LEASE, EPOCH));
    let mut replayed = good.clone();
    if let WorkerMessage::ConsoleAttachRequest(m) = &mut replayed {
        m.job_id = JobId::new(1, 2);
    }
    let (_, reply) = w.rpc(replayed);
    assert_eq!(
        status_of(&reply),
        ConsoleStatus::NotFound,
        "a MAC verifies only its own request"
    );

    let (s, reply) = w.rpc(good);
    assert_eq!(status_of(&reply), ConsoleStatus::Ok);
    let mut c = Stream { s, buf: Vec::new() };
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"hello$ ");
    c.send(CONSOLE_STDIN_EOF, &[]);
    assert_eq!(c.drain_all().exit, Some((ExitReason::Exited, 7)));
    w.wait_exit(job);
}

#[test]
fn api_with_the_peer_key_reaches_a_keyed_worker_and_a_wrong_key_does_not() {
    let (_tmp, _cp, mut w) = keyed_setup("rvisor-console-keyed-api", "echo");
    let stack = api_stack_with_key(&w, Some(PEER_KEY));
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);
    let mut c = api_attach(api, job, "", &stack.k1, &[]).expect("101 with the right key");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"hello$ ");
    let out = http(
        api,
        "GET",
        &format!("/v1/sandboxes/0:{}/output", job.sequence),
        &stack.k1,
    );
    assert_eq!((out.status, out.body.as_slice()), (200, &b"hello$ "[..]));

    for key in [None, Some(&b"not-the-worker-key"[..])] {
        let other = api_stack_on(&w, stack.log.clone(), key);
        let r = http(
            other.api.local_addr(),
            "GET",
            &format!("/v1/sandboxes/0:{}/output", job.sequence),
            &other.k1,
        );
        assert_eq!(
            r.status,
            409,
            "{key:?}: {}",
            String::from_utf8_lossy(&r.body)
        );
        assert_eq!(
            api_attach(other.api.local_addr(), job, "", &other.k1, &[]).err(),
            Some(409),
            "{key:?}"
        );
    }
    c.send(CONSOLE_STDIN_EOF, &[]);
    assert_eq!(c.drain_all().exit, Some((ExitReason::Exited, 7)));
    w.wait_exit(job);
}

#[test]
fn kill_on_close_when_the_client_vanishes_mid_paste() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-paste", "noread", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);
    let mut c = api_attach(api, job, "?kill_on_close=1", &stack.k1, &[]).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"ready\n");
    c.s.set_write_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut frame = Vec::new();
    put_console_frame(&mut frame, CONSOLE_STDIN, &[b'y'; 65536]);
    let mut sent = 0usize;
    while sent < 256 * MIB && c.s.write_all(&frame).is_ok() {
        sent += frame.len();
    }
    drop(c);

    let mut cp2 = w.cp.try_clone().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        while let Some((_, msg)) = read_msg(&mut cp2) {
            if let WorkerMessage::ExitReport(rep) = msg
                && rep.record.job_id == job
            {
                let _ = tx.send(rep.record.reason);
                return;
            }
        }
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(8)).ok(),
        Some(ExitReason::Killed)
    );
}

#[test]
fn a_busy_worker_is_not_reported_as_too_old() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-busy", "noread", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);
    let path = format!("/v1/sandboxes/0:{}/output", job.sequence);
    assert_eq!(http(api, "GET", &path, &stack.k1).status, 200);

    let idle: Vec<TcpStream> = (0..32)
        .map(|_| TcpStream::connect(w.listen).unwrap())
        .collect();
    thread::sleep(Duration::from_millis(200));
    let busy = http(api, "GET", &path, &stack.k1);
    assert_eq!(busy.status, 503, "{}", String::from_utf8_lossy(&busy.body));
    assert_eq!(api_attach(api, job, "", &stack.k1, &[]).err(), Some(503));
    drop(idle);

    let deadline = Instant::now() + WAIT;
    while http(api, "GET", &path, &stack.k1).status != 200 {
        assert!(Instant::now() < deadline, "worker never served again");
        thread::sleep(Duration::from_millis(100));
    }
}

fn find_resize_log(tmp: &TempDir) -> Option<String> {
    for entry in fs::read_dir(tmp.0.join("journal")).ok()?.flatten() {
        if entry.path().extension().is_some_and(|e| e == "resize")
            && let Ok(text) = fs::read_to_string(entry.path())
        {
            return Some(text);
        }
    }
    None
}

#[test]
fn console_resize_forwards_to_v3_warden_through_api() {
    let (tmp, _cp, mut w) = setup("rvisor-console-resize-v3", "resize_v3", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);

    let mut c = api_attach(api, job, "", &stack.k1, &[]).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"hello$ ");

    // Zero dimensions are ignored; valid resizes are forwarded in order.
    c.send(CONSOLE_RESIZE, &[0, 0, 0, 0]);
    c.send(CONSOLE_RESIZE, &[0, 0, 80, 0]);
    c.send(CONSOLE_RESIZE, &[40, 0, 120, 0]);

    let deadline = Instant::now() + WAIT;
    while find_resize_log(&tmp).as_deref() != Some("40x120\n") {
        assert!(
            Instant::now() < deadline,
            "v3 warden did not receive first ConsoleResize; log={:?}",
            find_resize_log(&tmp)
        );
        thread::sleep(Duration::from_millis(10));
    }

    c.send(CONSOLE_RESIZE, &[55, 0, 200, 0]);
    let deadline = Instant::now() + WAIT;
    while find_resize_log(&tmp).as_deref() != Some("40x120\n55x200\n") {
        assert!(
            Instant::now() < deadline,
            "v3 warden did not receive second ConsoleResize; log={:?}",
            find_resize_log(&tmp)
        );
        thread::sleep(Duration::from_millis(10));
    }

    c.send(CONSOLE_STDIN_EOF, &[]);
    assert_eq!(c.drain_all().exit, Some((ExitReason::Exited, 7)));
    w.wait_exit(job);
}

#[test]
fn console_resize_not_sent_to_v2_warden() {
    let (tmp, _cp, mut w) = setup("rvisor-console-resize-v2", "resize_v2", 0, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);

    let mut c = w.attach(job, 0);
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"hello$ ");

    c.send(CONSOLE_RESIZE, &[40, 0, 120, 0]);
    c.send(CONSOLE_STDIN, b"ok\n");
    c.until_output(&mut seen, b"ok\n");

    // Wait across several supervisor poll intervals to ensure no v3 frame is emitted.
    thread::sleep(Duration::from_millis(120));
    assert_eq!(find_resize_log(&tmp), None);

    c.send(CONSOLE_STDIN_EOF, &[]);
    assert_eq!(c.drain_all().exit, Some((ExitReason::Exited, 7)));
    let rec = w.wait_exit(job);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 7));
    assert_eq!(find_resize_log(&tmp), None);
}

#[cfg(target_os = "linux")]
#[test]
fn bare_job_has_no_console_on_attach_or_output() {
    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};

    let (tmp, _cp, mut w) = setup("rvisor-console-bare", "noread", 0, &[]);
    let store = LocalDirStore::open(tmp.0.join("blobs")).expect("open blob dir");
    let (image, _) = store
        .put_data(&fs::read("/bin/sh").expect("read /bin/sh"))
        .expect("put image");
    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: vec!["sh".into(), "-c".into(), "echo hi; sleep 30".into()],
            env: vec!["PATH=/usr/bin:/bin".into()],
            tty: false,
            options: Default::default(),
        })
        .expect("put bare spec");

    let job = JobId::new(1, 55);
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&job.sequence.to_le_bytes());
    request_id[8] = job.shard as u8;
    let item = SpawnItem {
        request_id,
        job_id: job,
        attempt: Attempt(1),
        epoch: EPOCH,
        source: SpawnSource::Bare { spec },
        mode: SpawnMode::Clone,
        limits: JobLimits {
            cpu_millis: 100,
            memory_mib: 64,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 1,
        environment_id: 0,
        mesh_ids: [0; 4],
    };
    send_msg(
        &mut w.cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LEADER,
            lease_term: LEASE,
            items: vec![item],
        }),
        job.sequence,
    );
    match w.next_reply() {
        WorkerMessage::SpawnAdmitReply(r) => assert_eq!(r.decision, AdmitDecision::Admitted),
        other => panic!("expected SpawnAdmitReply, got {other:?}"),
    }
    match w.next_reply() {
        WorkerMessage::SpawnReadyEvent(ev) => {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }), "{ev:?}")
        }
        other => panic!("expected SpawnReadyEvent, got {other:?}"),
    }

    assert_eq!(
        w.attach_with(job, 0, LEADER).err(),
        Some(ConsoleStatus::NoConsole)
    );
    assert_eq!(
        w.read_output(job, 0, LEASE, EPOCH),
        (ConsoleStatus::NoConsole, 0, Vec::new())
    );

    // Cleanly terminate the bare job so no sleep process lingers, and verify
    // exited bare jobs also report NoConsole.
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 0,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered),
        "{reply:?}"
    );
    w.wait_exit(job);

    assert_eq!(
        w.attach_with(job, 0, LEADER).err(),
        Some(ConsoleStatus::NoConsole)
    );
    assert_eq!(
        w.read_output(job, 0, LEASE, EPOCH),
        (ConsoleStatus::NoConsole, 0, Vec::new())
    );
}
