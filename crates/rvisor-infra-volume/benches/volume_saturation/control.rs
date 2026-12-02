//! Length-prefixed binary control protocol between the `volume_saturation` driver and peer processes.

use std::collections::BTreeMap;
use std::env;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_warden_volume::{InodeId, VolumeId};

use crate::core::{
    BlobKind, ClockOffsetSample, ExpectedWriterState, ObserverReport, RunParams, ScenarioKind,
    VerifierReport, WriterReport, compute_clock_offset_from_pings, now_unix_ns,
    open_peer_tcp_mount, run_observer, run_verifier, run_writer,
};

const MAX_CTRL_FRAME_LEN: usize = 64 * 1024 * 1024;
const CTRL_TIMEOUT: Duration = Duration::from_secs(600);
pub const ACCEPT_PEER_TIMEOUT: Duration = Duration::from_secs(30);

const TAG_PING: u8 = 1;
const TAG_PONG: u8 = 2;
const TAG_ASSIGN: u8 = 3;
const TAG_READY: u8 = 4;
const TAG_GO: u8 = 5;
const TAG_RESULT: u8 = 6;
const TAG_ERROR: u8 = 7;

#[derive(Clone, Debug)]
pub enum PeerRole {
    Writer {
        writer_id: u32,
    },
    Observer {
        reader_id: u32,
    },
    Verifier {
        expected_writers: Vec<ExpectedWriterState>,
    },
}

#[derive(Clone, Debug)]
pub struct PeerAssignment {
    pub service_addr: String,
    pub blob_dir: String,
    pub run_id: String,
    pub volume_id: VolumeId,
    pub job_id: JobId,
    pub role: PeerRole,
    pub scenario: ScenarioKind,
    pub writer_count: u32,
    pub op_size_bytes: u64,
    pub shared_inode: InodeId,
    pub warmup_ms: u64,
    pub window_ms: u64,
}

#[derive(Clone, Debug)]
pub enum PeerOutcome {
    Writer(WriterReport),
    Observer(ObserverReport),
    Verifier(VerifierReport),
}

#[derive(Clone, Debug)]
pub enum CtrlMessage {
    Ping { seq: u32 },
    Pong { seq: u32, peer_unix_ns: u64 },
    Assign(Box<PeerAssignment>),
    Ready { blob_kind: BlobKind },
    Go { start_unix_ns: u64 },
    Result(Box<PeerOutcome>),
    Error(String),
}

struct WriterBuf(Vec<u8>);

impl WriterBuf {
    fn new(tag: u8) -> Self {
        let mut v = Vec::with_capacity(64);
        v.push(tag);
        Self(v)
    }

    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn f64(&mut self, v: f64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
    }

    fn err_map(&mut self, map: &BTreeMap<String, u64>) {
        self.u32(map.len() as u32);
        for (k, &v) in map {
            self.str(k);
            self.u64(v);
        }
    }
}

struct ReaderBuf<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ReaderBuf<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).ok_or("control cursor overflow")?;
        if end > self.buf.len() {
            return Err(format!(
                "short control frame: need {end}, have {}",
                self.buf.len()
            ));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().expect("2B")))
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4B")))
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8B")))
    }

    fn f64(&mut self) -> Result<f64, String> {
        Ok(f64::from_le_bytes(self.take(8)?.try_into().expect("8B")))
    }

    fn string(&mut self) -> Result<String, String> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| "invalid UTF-8 in control frame".to_owned())
    }

    fn err_map(&mut self) -> Result<BTreeMap<String, u64>, String> {
        let n = self.u32()? as usize;
        let mut map = BTreeMap::new();
        for _ in 0..n {
            let k = self.string()?;
            let v = self.u64()?;
            map.insert(k, v);
        }
        Ok(map)
    }
}

pub fn send_ctrl(stream: &mut TcpStream, msg: &CtrlMessage) -> Result<(), String> {
    let payload = encode_ctrl(msg);
    if payload.len() > MAX_CTRL_FRAME_LEN {
        return Err(format!("control frame too large: {}", payload.len()));
    }
    let len_bytes = (payload.len() as u32).to_le_bytes();
    stream
        .write_all(&len_bytes)
        .and_then(|()| stream.write_all(&payload))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("send control message: {e}"))
}

pub fn recv_ctrl_opt(stream: &mut TcpStream) -> Result<Option<CtrlMessage>, String> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(format!("recv control length: {e}")),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CTRL_FRAME_LEN {
        return Err(format!("invalid control frame length {len}"));
    }
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .map_err(|e| format!("recv control payload: {e}"))?;
    decode_ctrl(&payload).map(Some)
}

pub fn recv_ctrl(stream: &mut TcpStream) -> Result<CtrlMessage, String> {
    recv_ctrl_opt(stream)?.ok_or_else(|| "control connection closed unexpectedly".to_owned())
}

fn encode_ctrl(msg: &CtrlMessage) -> Vec<u8> {
    match msg {
        CtrlMessage::Ping { seq } => {
            let mut w = WriterBuf::new(TAG_PING);
            w.u32(*seq);
            w.0
        }
        CtrlMessage::Pong { seq, peer_unix_ns } => {
            let mut w = WriterBuf::new(TAG_PONG);
            w.u32(*seq);
            w.u64(*peer_unix_ns);
            w.0
        }
        CtrlMessage::Assign(a) => {
            let mut w = WriterBuf::new(TAG_ASSIGN);
            w.str(&a.service_addr);
            w.str(&a.blob_dir);
            w.str(&a.run_id);
            w.u64(a.volume_id);
            w.u16(a.job_id.shard);
            w.u64(a.job_id.sequence);
            match &a.role {
                PeerRole::Writer { writer_id } => {
                    w.u8(1);
                    w.u32(*writer_id);
                }
                PeerRole::Observer { reader_id } => {
                    w.u8(2);
                    w.u32(*reader_id);
                }
                PeerRole::Verifier { expected_writers } => {
                    w.u8(3);
                    w.u32(expected_writers.len() as u32);
                    for st in expected_writers {
                        w.u32(st.writer_id);
                        w.u64(st.total_acked_seq);
                        match st.maybe_unacked_seq {
                            Some(u) => {
                                w.u8(1);
                                w.u64(u);
                            }
                            None => w.u8(0),
                        }
                    }
                }
            }
            w.u8(a.scenario as u8);
            w.u32(a.writer_count);
            w.u64(a.op_size_bytes);
            w.u64(a.shared_inode);
            w.u64(a.warmup_ms);
            w.u64(a.window_ms);
            w.0
        }
        CtrlMessage::Ready { blob_kind } => {
            let mut w = WriterBuf::new(TAG_READY);
            w.u8(*blob_kind as u8);
            w.0
        }
        CtrlMessage::Go { start_unix_ns } => {
            let mut w = WriterBuf::new(TAG_GO);
            w.u64(*start_unix_ns);
            w.0
        }
        CtrlMessage::Result(outcome) => {
            let mut w = WriterBuf::new(TAG_RESULT);
            match outcome.as_ref() {
                PeerOutcome::Writer(r) => {
                    w.u8(1);
                    w.u32(r.writer_id);
                    w.u64(r.total_acked_seq);
                    match r.maybe_unacked_seq {
                        Some(u) => {
                            w.u8(1);
                            w.u64(u);
                        }
                        None => w.u8(0),
                    }
                    w.u64(r.measured_ops);
                    w.u64(r.measured_bytes);
                    w.u64(r.max_op_wait_ns);
                    w.f64(r.cpu_per_s);
                    w.u64(r.corrupt_reads);
                    w.u32(r.corrupt_details.len() as u32);
                    for d in &r.corrupt_details {
                        w.str(d);
                    }
                    w.err_map(&r.errors);
                    w.u32(r.acks.len() as u32);
                    for &(seq, ts) in &r.acks {
                        w.u64(seq);
                        w.u64(ts);
                    }
                }
                PeerOutcome::Observer(r) => {
                    w.u8(2);
                    w.u32(r.reader_id);
                    w.f64(r.cpu_per_s);
                    w.u64(r.skipped_records);
                    w.err_map(&r.errors);
                    w.u64(r.corrupt_records);
                    w.u32(r.corrupt_details.len() as u32);
                    for d in &r.corrupt_details {
                        w.str(d);
                    }
                    w.u32(r.observations.len() as u32);
                    for &(wid, seq, ts) in &r.observations {
                        w.u32(wid);
                        w.u64(seq);
                        w.u64(ts);
                    }
                }
                PeerOutcome::Verifier(r) => {
                    w.u8(3);
                    w.u64(r.lost_count);
                    w.u32(r.details.len() as u32);
                    for d in &r.details {
                        w.str(d);
                    }
                }
            }
            w.0
        }
        CtrlMessage::Error(msg) => {
            let mut w = WriterBuf::new(TAG_ERROR);
            w.str(msg);
            w.0
        }
    }
}

fn decode_ctrl(payload: &[u8]) -> Result<CtrlMessage, String> {
    let mut r = ReaderBuf::new(payload);
    let tag = r.u8()?;
    match tag {
        TAG_PING => Ok(CtrlMessage::Ping { seq: r.u32()? }),
        TAG_PONG => Ok(CtrlMessage::Pong {
            seq: r.u32()?,
            peer_unix_ns: r.u64()?,
        }),
        TAG_ASSIGN => {
            let service_addr = r.string()?;
            let blob_dir = r.string()?;
            let run_id = r.string()?;
            let volume_id = r.u64()?;
            let shard = r.u16()?;
            let sequence = r.u64()?;
            let role = match r.u8()? {
                1 => PeerRole::Writer {
                    writer_id: r.u32()?,
                },
                2 => PeerRole::Observer {
                    reader_id: r.u32()?,
                },
                3 => {
                    let n = r.u32()? as usize;
                    let mut exp = Vec::with_capacity(n);
                    for _ in 0..n {
                        let writer_id = r.u32()?;
                        let total_acked_seq = r.u64()?;
                        let maybe_unacked_seq = match r.u8()? {
                            0 => None,
                            1 => Some(r.u64()?),
                            v => return Err(format!("invalid maybe_unacked tag {v}")),
                        };
                        exp.push(ExpectedWriterState {
                            writer_id,
                            total_acked_seq,
                            maybe_unacked_seq,
                        });
                    }
                    PeerRole::Verifier {
                        expected_writers: exp,
                    }
                }
                v => return Err(format!("invalid peer role discriminant {v}")),
            };
            let sc_u8 = r.u8()?;
            let scenario = ScenarioKind::from_u8(sc_u8)
                .ok_or_else(|| format!("invalid scenario discriminant {sc_u8}"))?;
            let writer_count = r.u32()?;
            let op_size_bytes = r.u64()?;
            let shared_inode = r.u64()?;
            let warmup_ms = r.u64()?;
            let window_ms = r.u64()?;
            Ok(CtrlMessage::Assign(Box::new(PeerAssignment {
                service_addr,
                blob_dir,
                run_id,
                volume_id,
                job_id: JobId::new(shard, sequence),
                role,
                scenario,
                writer_count,
                op_size_bytes,
                shared_inode,
                warmup_ms,
                window_ms,
            })))
        }
        TAG_READY => {
            let bk_u8 = r.u8()?;
            let blob_kind = BlobKind::from_u8(bk_u8)
                .ok_or_else(|| format!("invalid blob_kind discriminant {bk_u8}"))?;
            Ok(CtrlMessage::Ready { blob_kind })
        }
        TAG_GO => Ok(CtrlMessage::Go {
            start_unix_ns: r.u64()?,
        }),
        TAG_RESULT => {
            let outcome = match r.u8()? {
                1 => {
                    let writer_id = r.u32()?;
                    let total_acked_seq = r.u64()?;
                    let maybe_unacked_seq = match r.u8()? {
                        0 => None,
                        1 => Some(r.u64()?),
                        v => return Err(format!("invalid maybe_unacked tag {v}")),
                    };
                    let measured_ops = r.u64()?;
                    let measured_bytes = r.u64()?;
                    let max_op_wait_ns = r.u64()?;
                    let cpu_per_s = r.f64()?;
                    let corrupt_reads = r.u64()?;
                    let n_cd = r.u32()? as usize;
                    let mut corrupt_details = Vec::with_capacity(n_cd);
                    for _ in 0..n_cd {
                        corrupt_details.push(r.string()?);
                    }
                    let errors = r.err_map()?;
                    let n_acks = r.u32()? as usize;
                    let mut acks = Vec::with_capacity(n_acks);
                    for _ in 0..n_acks {
                        acks.push((r.u64()?, r.u64()?));
                    }
                    PeerOutcome::Writer(WriterReport {
                        writer_id,
                        total_acked_seq,
                        maybe_unacked_seq,
                        measured_ops,
                        measured_bytes,
                        max_op_wait_ns,
                        cpu_per_s,
                        corrupt_reads,
                        corrupt_details,
                        errors,
                        acks,
                    })
                }
                2 => {
                    let reader_id = r.u32()?;
                    let cpu_per_s = r.f64()?;
                    let skipped_records = r.u64()?;
                    let errors = r.err_map()?;
                    let corrupt_records = r.u64()?;
                    let n_cd = r.u32()? as usize;
                    let mut corrupt_details = Vec::with_capacity(n_cd);
                    for _ in 0..n_cd {
                        corrupt_details.push(r.string()?);
                    }
                    let n_obs = r.u32()? as usize;
                    let mut observations = Vec::with_capacity(n_obs);
                    for _ in 0..n_obs {
                        observations.push((r.u32()?, r.u64()?, r.u64()?));
                    }
                    PeerOutcome::Observer(ObserverReport {
                        reader_id,
                        cpu_per_s,
                        skipped_records,
                        errors,
                        corrupt_records,
                        corrupt_details,
                        observations,
                    })
                }
                3 => {
                    let lost_count = r.u64()?;
                    let n_det = r.u32()? as usize;
                    let mut details = Vec::with_capacity(n_det);
                    for _ in 0..n_det {
                        details.push(r.string()?);
                    }
                    PeerOutcome::Verifier(VerifierReport {
                        lost_count,
                        details,
                    })
                }
                v => return Err(format!("invalid outcome discriminant {v}")),
            };
            Ok(CtrlMessage::Result(Box::new(outcome)))
        }
        TAG_ERROR => Ok(CtrlMessage::Error(r.string()?)),
        v => Err(format!("invalid control tag {v}")),
    }
}

/// Measure peer clock offset (`peer_unix_ns - (t0 + t1) / 2`) and uncertainty (`min_rtt / 2`)
/// from the minimum-RTT round over `rounds` pings.
pub fn measure_clock_offset(
    stream: &mut TcpStream,
    rounds: u32,
) -> Result<ClockOffsetSample, String> {
    let mut samples = Vec::with_capacity(rounds as usize);
    for seq in 0..rounds {
        let t0 = now_unix_ns();
        send_ctrl(stream, &CtrlMessage::Ping { seq })?;
        match recv_ctrl(stream)? {
            CtrlMessage::Pong {
                seq: got,
                peer_unix_ns,
            } if got == seq => {
                let t1 = now_unix_ns();
                samples.push((t0, peer_unix_ns, t1));
            }
            other => return Err(format!("unexpected ping reply: {other:?}")),
        }
    }
    compute_clock_offset_from_pings(&samples)
        .ok_or_else(|| "no ping rounds executed for clock offset measurement".to_owned())
}

/// Accept a connection from a freshly spawned peer process with a timeout, failing promptly if
/// `child` exits before connecting.
pub fn accept_with_timeout(
    listener: &TcpListener,
    child: &mut Child,
    timeout: Duration,
) -> Result<TcpStream, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set peer listener nonblocking: {e}"))?;
    let deadline = Instant::now() + timeout;
    let res = loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                break Ok(stream);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if let Ok(Some(status)) = child.try_wait() {
                    break Err(format!("spawned peer exited ({status}) before connecting"));
                }
                if Instant::now() >= deadline {
                    break Err(format!(
                        "timed out after {}s waiting for spawned peer to connect",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => break Err(format!("accept spawned peer: {e}")),
        }
    };
    let _ = listener.set_nonblocking(false);
    res
}

/// Connect to a driver control socket and execute one peer assignment.
pub fn run_peer_connect(driver_addr: &str) -> Result<(), String> {
    let mut stream =
        TcpStream::connect(driver_addr).map_err(|e| format!("peer connect {driver_addr}: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(CTRL_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CTRL_TIMEOUT));
    serve_one_peer_stream(&mut stream)
}

struct PeerChildGuard(Child);

impl PeerChildGuard {
    fn wait_clean(mut self) {
        let _ = self.0.wait();
        std::mem::forget(self);
    }
}

impl Drop for PeerChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Listen as a reusable remote peer agent accepting concurrent assignments from a remote driver.
///
/// Each accepted connection runs in its own thread: `Ping` probes are answered inline (for tight
/// RTT/clock-offset bounds), and each `Assign` spawns an isolated child process inheriting this
/// agent's environment (including any S3 credentials) so every peer has its own process and
/// `/proc/self/stat` CPU accounting.
pub fn run_peer_listen(listen_addr: &str) -> Result<(), String> {
    let self_exe = env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let listener =
        TcpListener::bind(listen_addr).map_err(|e| format!("peer listen failed: {e}"))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("peer local_addr: {e}"))?;
    println!("peer_listening={local}");
    let _ = io::stdout().flush();

    for conn in listener.incoming() {
        let mut stream = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("peer accept error: {e}");
                continue;
            }
        };
        let exe = self_exe.clone();
        thread::spawn(move || {
            let _ = stream.set_nodelay(true);
            let _ = stream.set_read_timeout(Some(CTRL_TIMEOUT));
            let _ = stream.set_write_timeout(Some(CTRL_TIMEOUT));
            if let Err(e) = handle_agent_connection(&exe, &mut stream) {
                eprintln!("peer assignment error: {e}");
            }
        });
    }
    Ok(())
}

fn handle_agent_connection(self_exe: &Path, driver_stream: &mut TcpStream) -> Result<(), String> {
    let assign = loop {
        match recv_ctrl_opt(driver_stream)? {
            None => return Ok(()),
            Some(CtrlMessage::Ping { seq }) => {
                send_ctrl(
                    driver_stream,
                    &CtrlMessage::Pong {
                        seq,
                        peer_unix_ns: now_unix_ns(),
                    },
                )?;
            }
            Some(CtrlMessage::Assign(a)) => break a,
            Some(other) => return Err(format!("expected Ping or Assign, got {other:?}")),
        }
    };

    let local_listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind agent child listener: {e}"))?;
    let local_addr = local_listener
        .local_addr()
        .map_err(|e| format!("agent child local_addr: {e}"))?;

    let child = Command::new(self_exe)
        .args(["peer", "--connect", &local_addr.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("spawn peer child: {e}"))?;
    let mut guard = PeerChildGuard(child);

    let mut child_stream = accept_with_timeout(&local_listener, &mut guard.0, ACCEPT_PEER_TIMEOUT)?;
    let _ = child_stream.set_nodelay(true);
    let _ = child_stream.set_read_timeout(Some(CTRL_TIMEOUT));
    let _ = child_stream.set_write_timeout(Some(CTRL_TIMEOUT));

    send_ctrl(&mut child_stream, &CtrlMessage::Assign(assign))?;
    let ready_msg = recv_ctrl(&mut child_stream)?;
    let is_ready = matches!(ready_msg, CtrlMessage::Ready { .. });
    send_ctrl(driver_stream, &ready_msg)?;
    if !is_ready {
        return Ok(());
    }

    let go_msg = recv_ctrl(driver_stream)?;
    send_ctrl(&mut child_stream, &go_msg)?;

    let outcome_msg = recv_ctrl(&mut child_stream)?;
    send_ctrl(driver_stream, &outcome_msg)?;
    drop(child_stream);
    guard.wait_clean();
    Ok(())
}

fn serve_one_peer_stream(stream: &mut TcpStream) -> Result<(), String> {
    let assign = loop {
        match recv_ctrl_opt(stream)? {
            None => return Ok(()),
            Some(CtrlMessage::Ping { seq }) => {
                send_ctrl(
                    stream,
                    &CtrlMessage::Pong {
                        seq,
                        peer_unix_ns: now_unix_ns(),
                    },
                )?;
            }
            Some(CtrlMessage::Assign(a)) => break a,
            Some(other) => return Err(format!("expected Ping or Assign, got {other:?}")),
        }
    };

    let svc_addr: SocketAddr = assign
        .service_addr
        .to_socket_addrs()
        .map_err(|e| format!("resolve service addr: {e}"))?
        .next()
        .ok_or_else(|| "service addr resolved to nothing".to_owned())?;

    let cache_last_blob = matches!(assign.role, PeerRole::Verifier { .. });
    let (mount, blob_kind) = match open_peer_tcp_mount(
        svc_addr,
        Path::new(&assign.blob_dir),
        &assign.run_id,
        assign.volume_id,
        assign.job_id,
        cache_last_blob,
    ) {
        Ok(m) => m,
        Err(e) => {
            let _ = send_ctrl(stream, &CtrlMessage::Error(e.clone()));
            return Err(e);
        }
    };

    send_ctrl(stream, &CtrlMessage::Ready { blob_kind })?;

    let start_unix_ns = match recv_ctrl(stream)? {
        CtrlMessage::Go { start_unix_ns } => start_unix_ns,
        other => return Err(format!("expected Go, got {other:?}")),
    };

    let params = RunParams {
        scenario: assign.scenario,
        writer_count: assign.writer_count,
        op_size_bytes: assign.op_size_bytes,
        shared_inode: assign.shared_inode,
        start_unix_ns,
        warmup_ms: assign.warmup_ms,
        window_ms: assign.window_ms,
    };

    let outcome = match assign.role {
        PeerRole::Writer { writer_id } => {
            run_writer(&mount, writer_id, &params).map(PeerOutcome::Writer)
        }
        PeerRole::Observer { reader_id } => {
            run_observer(&mount, reader_id, &params).map(PeerOutcome::Observer)
        }
        PeerRole::Verifier { expected_writers } => {
            run_verifier(&mount, &params, &expected_writers).map(PeerOutcome::Verifier)
        }
    };

    match outcome {
        Ok(out) => send_ctrl(stream, &CtrlMessage::Result(Box::new(out))),
        Err(e) => {
            let _ = send_ctrl(stream, &CtrlMessage::Error(e.clone()));
            Err(e)
        }
    }
}
