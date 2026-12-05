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

use rvisor_protocol::console::{
    CONSOLE_EXIT, CONSOLE_OUTPUT, CONSOLE_START, parse_console_exit, put_console_frame,
};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ConsoleAttachRequest, ConsoleReadRequest,
    ConsoleStatus, ExitReason, ExitRecord, FrameHeader, HashAlgorithm, JobId, JobLimits,
    JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    RECORD_VERSION, ReadyOutcome, RuntimeControlMessage, SpawnBatch, SpawnItem, SpawnMode,
    SpawnSource, WorkerMessage,
};

pub(crate) const LEADER: LeaderTerm = LeaderTerm(3);
pub(crate) const LEASE: LeaseTerm = LeaseTerm(5);
pub(crate) const EPOCH: PlacementEpoch = PlacementEpoch(1);
pub(crate) const WORKER_ID: u64 = 11;
pub(crate) const WAIT: Duration = Duration::from_secs(10);
pub(crate) const MIB: usize = 1 << 20;

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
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

pub(crate) fn launcher(dir: &Path, mode: &str, bulk: usize) -> PathBuf {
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

pub(crate) fn console_warden_helper() {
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

pub(crate) fn pattern(from: usize, len: usize) -> Vec<u8> {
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
) -> Result<(FrameHeader, RuntimeControlMessage), bool> {
    loop {
        if buf.len() >= FrameHeader::WIRE_LEN {
            let hdr = FrameHeader::decode(&buf[..FrameHeader::WIRE_LEN]).unwrap();
            let total = FrameHeader::WIRE_LEN + hdr.payload_len as usize;
            if buf.len() >= total {
                let (hdr, msg) = RuntimeControlMessage::decode_frame(&buf[..total]).unwrap();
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
            Ok((_, RuntimeControlMessage::StartColdBoot(s))) => break s,
            Ok(_) | Err(false) => {}
            Err(true) => return,
        }
    };
    let _ = conn.write_all(&RuntimeControlMessage::Ready.encode_frame(1).unwrap());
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
        let _ = conn.write_all(&RuntimeControlMessage::Exited(rec).encode_frame(2).unwrap());
    };
    while Instant::now() < deadline {
        if let Ok(code) = rx.try_recv() {
            exit(&mut conn, ExitReason::Exited, code);
            return;
        }
        match read_warden_msg(&mut conn, &mut buf) {
            Ok((
                hdr,
                RuntimeControlMessage::Hello {
                    max_protocol_version,
                    ..
                },
            )) => {
                let negotiated = match mode {
                    "resize_v3" => max_protocol_version.min(PROTOCOL_VERSION),
                    "resize_v2" => max_protocol_version.min(2),
                    _ => continue,
                };
                let ack = RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version: negotiated,
                };
                let _ = conn.write_all(
                    &ack.encode_frame_with_version(negotiated, hdr.correlation_id)
                        .unwrap(),
                );
            }
            Ok((hdr, RuntimeControlMessage::ConsoleResize { rows, cols })) => {
                assert!(
                    mode != "resize_v2",
                    "v2-negotiated warden must never receive ConsoleResize"
                );
                assert_eq!(hdr.version, rvisor_protocol::PROTOCOL_VERSION);
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&resize_log)
                    .unwrap();
                writeln!(f, "{rows}x{cols}").unwrap();
            }
            Ok((_, RuntimeControlMessage::Terminate(_))) => {
                exit(&mut conn, ExitReason::Killed, -9);
                return;
            }
            Ok((_, RuntimeControlMessage::QueryStatus)) => {
                let msg = RuntimeControlMessage::Status(rvisor_protocol::RuntimeStatus::Running);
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

pub(crate) struct Worker {
    _child: ChildGuard,
    #[cfg(target_os = "linux")]
    pid: u32,
    pub(crate) cp: TcpStream,
    pub(crate) listen: SocketAddr,
}

pub(crate) fn read_msg(s: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    s.read_exact(&mut hdr).ok()?;
    let h = FrameHeader::decode(&hdr).unwrap();
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    s.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    let (h, msg) = WorkerMessage::decode_frame(&full).unwrap();
    Some((h.correlation_id, msg))
}

pub(crate) fn send_msg(s: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    s.write_all(
        &msg.encode_frame_with_version(PROTOCOL_VERSION, corr)
            .unwrap(),
    )
    .unwrap();
}

pub(crate) fn start_worker(
    tmp: &TempDir,
    cp: &TcpListener,
    warden: &Path,
    extra: &[&str],
) -> Worker {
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
    #[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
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

    pub(crate) fn next_reply(&mut self) -> WorkerMessage {
        loop {
            match self.next() {
                WorkerMessage::ExitReport(_) => {}
                msg => return msg,
            }
        }
    }

    pub(crate) fn spawn(&mut self, job_id: JobId) {
        let mut request_id = [0u8; 16];
        request_id[..8].copy_from_slice(&job_id.sequence.to_le_bytes());
        request_id[8] = job_id.shard as u8;
        let item = SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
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
            runtime: JobRuntime::Warden,
            limits: JobLimits {
                cpu_millis: 10,
                memory_mib: 1,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 1,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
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

    pub(crate) fn wait_exit(&mut self, job_id: JobId) -> ExitRecord {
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

    pub(crate) fn rpc(&self, msg: WorkerMessage) -> (TcpStream, WorkerMessage) {
        let mut s = TcpStream::connect(self.listen).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        s.set_write_timeout(Some(WAIT)).unwrap();
        send_msg(&mut s, &msg, 9);
        let (corr, reply) = read_msg(&mut s).expect("worker closed without reply");
        assert_eq!(corr, 9);
        (s, reply)
    }

    pub(crate) fn attach_with(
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

    pub(crate) fn attach(&self, job_id: JobId, offset: u64) -> Stream {
        self.attach_with(job_id, offset, LEADER).expect("attach")
    }

    pub(crate) fn read_output(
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

    #[cfg(target_os = "linux")]
    pub(crate) fn open_fds(&self) -> usize {
        fs::read_dir(format!("/proc/{}/fd", self.pid))
            .unwrap()
            .count()
    }
}

// ---------------------------------------------------------------------------
// Console stream client.
// ---------------------------------------------------------------------------

pub(crate) struct Stream {
    pub(crate) s: TcpStream,
    pub(crate) buf: Vec<u8>,
}

#[derive(Debug, PartialEq)]
enum Frame {
    Start(u64),
    Output(Vec<u8>),
    Exit(ExitReason, i32),
    Other(u8),
}

#[derive(Default, Debug)]
pub(crate) struct Seen {
    pub(crate) starts: Vec<u64>,
    pub(crate) output: Vec<u8>,
    pub(crate) exit: Option<(ExitReason, i32)>,
    pub(crate) after_exit: usize,
}

impl Stream {
    pub(crate) fn send(&mut self, ty: u8, payload: &[u8]) {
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

    pub(crate) fn until_output(&mut self, seen: &mut Seen, want: &[u8]) {
        while !seen.output.ends_with(want) {
            assert!(
                self.read_into(seen),
                "stream ended before {want:?}: {seen:?}"
            );
        }
    }

    pub(crate) fn drain_all(&mut self) -> Seen {
        let mut seen = Seen::default();
        while self.read_into(&mut seen) {}
        seen
    }
}

pub(crate) fn setup(
    prefix: &str,
    mode: &str,
    bulk: usize,
    extra: &[&str],
) -> (TempDir, TcpListener, Worker) {
    let tmp = TempDir::new(prefix);
    let warden = launcher(&tmp.0, mode, bulk);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let worker = start_worker(&tmp, &cp, &warden, extra);
    (tmp, cp, worker)
}
