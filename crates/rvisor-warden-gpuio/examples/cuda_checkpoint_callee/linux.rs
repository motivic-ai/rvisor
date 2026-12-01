use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use rvisor_warden_gpuio::checkpoint_caller::{
    CheckpointOp, CudaCheckpointCallee, FRAME_HEADER_LEN, FrameHeader, Request, RequestKind,
    Response, ResponseBody, serve,
};
use rvisor_warden_gpuio::cuda_checkpoint::{
    CUDA_ERROR_ILLEGAL_STATE, CuCheckpointState, CudaCheckpointError, LibcudaCheckpoint,
    validate_pid,
};

const USAGE: &str = "\
Usage:
  cuda_checkpoint_callee --self-test
  cuda_checkpoint_callee --socket <path> [--scripted] [--once]
                         [--timeout-pid <pid>] [--exit-on-op <op>]
                         [--record-file <path>]";

type UuidPair = ([u8; 16], [u8; 16]);
type RecordedRemap = (i32, Vec<UuidPair>);

struct ScriptedCallee {
    states: BTreeMap<i32, CuCheckpointState>,
    timeout_pid: Option<i32>,
    exit_on_op: Option<CheckpointOp>,
    record_file: Option<PathBuf>,
    recorded_remaps: Vec<RecordedRemap>,
}

impl ScriptedCallee {
    fn new(
        timeout_pid: Option<i32>,
        exit_on_op: Option<CheckpointOp>,
        record_file: Option<PathBuf>,
    ) -> Self {
        Self {
            states: BTreeMap::new(),
            timeout_pid,
            exit_on_op,
            record_file,
            recorded_remaps: Vec::new(),
        }
    }

    fn maybe_exit(&self, op: CheckpointOp) {
        if self.exit_on_op == Some(op) {
            std::process::exit(2);
        }
    }

    fn current_state(&self, pid: i32) -> CuCheckpointState {
        self.states
            .get(&pid)
            .copied()
            .unwrap_or(CuCheckpointState::Running)
    }
}

impl CudaCheckpointCallee for ScriptedCallee {
    fn get_state(&mut self, pid: i32) -> Result<CuCheckpointState, CudaCheckpointError> {
        validate_pid(pid)?;
        self.maybe_exit(CheckpointOp::GetState);
        Ok(self.current_state(pid))
    }

    fn get_restore_tid(&mut self, pid: i32) -> Result<Option<u32>, CudaCheckpointError> {
        validate_pid(pid)?;
        self.maybe_exit(CheckpointOp::GetRestoreThreadId);
        let tid = (pid as u32).saturating_add(10_000).max(1);
        Ok(Some(tid))
    }

    fn lock(&mut self, pid: i32, _timeout_ms: u32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.maybe_exit(CheckpointOp::Lock);
        if self.timeout_pid == Some(pid) {
            return Err(CudaCheckpointError::Timeout);
        }
        if self.current_state(pid) != CuCheckpointState::Running {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Locked);
        Ok(())
    }

    fn checkpoint(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.maybe_exit(CheckpointOp::Checkpoint);
        if self.current_state(pid) != CuCheckpointState::Locked {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Checkpointed);
        Ok(())
    }

    fn restore(
        &mut self,
        pid: i32,
        uuid_pairs: &[([u8; 16], [u8; 16])],
    ) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.maybe_exit(CheckpointOp::Restore);
        if self.current_state(pid) != CuCheckpointState::Checkpointed {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.recorded_remaps.push((pid, uuid_pairs.to_vec()));
        if let Some(path) = &self.record_file
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
        {
            let pairs: Vec<String> = uuid_pairs
                .iter()
                .map(|(old, new)| format!("{}={}", hex_bytes(old), hex_bytes(new)))
                .collect();
            let _ = writeln!(f, "restore {pid} {}", pairs.join(","));
        }
        self.states.insert(pid, CuCheckpointState::Locked);
        Ok(())
    }

    fn unlock(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.maybe_exit(CheckpointOp::Unlock);
        if self.current_state(pid) != CuCheckpointState::Locked {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Running);
        Ok(())
    }
}

fn hex_bytes(bytes: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn parse_op(s: &str) -> Result<CheckpointOp, String> {
    match s {
        "get-state" => Ok(CheckpointOp::GetState),
        "get-restore-tid" => Ok(CheckpointOp::GetRestoreThreadId),
        "lock" => Ok(CheckpointOp::Lock),
        "checkpoint" => Ok(CheckpointOp::Checkpoint),
        "restore" => Ok(CheckpointOp::Restore),
        "unlock" => Ok(CheckpointOp::Unlock),
        other => Err(format!("unknown --exit-on-op value `{other}`")),
    }
}

struct CliArgs {
    self_test: bool,
    socket: Option<PathBuf>,
    scripted: bool,
    once: bool,
    timeout_pid: Option<i32>,
    exit_on_op: Option<CheckpointOp>,
    record_file: Option<PathBuf>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut out = CliArgs {
        self_test: false,
        socket: None,
        scripted: false,
        once: false,
        timeout_pid: None,
        exit_on_op: None,
        record_file: None,
    };

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            "--self-test" => out.self_test = true,
            "--scripted" => out.scripted = true,
            "--once" => out.once = true,
            "--socket" => {
                let val = args.next().ok_or("--socket requires a path")?;
                out.socket = Some(PathBuf::from(val));
            }
            "--timeout-pid" => {
                let val = args.next().ok_or("--timeout-pid requires a PID")?;
                let pid: i32 = val
                    .parse()
                    .map_err(|_| format!("invalid --timeout-pid `{val}`"))?;
                out.timeout_pid = Some(pid);
            }
            "--exit-on-op" => {
                let val = args.next().ok_or("--exit-on-op requires an op name")?;
                out.exit_on_op = Some(parse_op(&val)?);
            }
            "--record-file" => {
                let val = args.next().ok_or("--record-file requires a path")?;
                out.record_file = Some(PathBuf::from(val));
            }
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }
    Ok(out)
}

fn serve_socket<C: CudaCheckpointCallee>(
    socket_path: &PathBuf,
    once: bool,
    callee: &mut C,
) -> io::Result<()> {
    let listener = UnixListener::bind(socket_path)?;
    // Signal readiness to a parent process after bind/listen succeeds.
    println!("READY");
    io::stdout().flush()?;

    for conn in listener.incoming() {
        let mut reader = conn?;
        let mut writer = reader.try_clone()?;
        let _ = serve(&mut reader, &mut writer, callee);
        if once {
            break;
        }
    }
    Ok(())
}

static SELF_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> io::Result<Self> {
        let seq = SELF_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-ckpt-callee-selftest-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn send_and_recv(stream: &mut UnixStream, req: &Request) -> Result<Response, String> {
    let bytes = req.encode().map_err(|e| e.to_string())?;
    stream.write_all(&bytes).map_err(|e| e.to_string())?;
    let mut hdr_buf = [0u8; FRAME_HEADER_LEN];
    stream.read_exact(&mut hdr_buf).map_err(|e| e.to_string())?;
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| e.to_string())?;
    let mut frame = vec![0u8; FRAME_HEADER_LEN + hdr.payload_len as usize];
    frame[..FRAME_HEADER_LEN].copy_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        stream
            .read_exact(&mut frame[FRAME_HEADER_LEN..])
            .map_err(|e| e.to_string())?;
    }
    Response::decode(&frame).map_err(|e| e.to_string())
}

fn run_self_test() -> Result<(), String> {
    let dir = TempDir::new().map_err(|e| format!("temp dir: {e}"))?;
    let sock_path = dir.0.join("callee.sock");
    let listener = UnixListener::bind(&sock_path).map_err(|e| format!("bind: {e}"))?;

    let server = thread::spawn(move || -> Result<Vec<RecordedRemap>, String> {
        let (mut reader, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
        let mut writer = reader.try_clone().map_err(|e| format!("clone: {e}"))?;
        let mut callee = ScriptedCallee::new(None, None, None);
        serve(&mut reader, &mut writer, &mut callee).map_err(|e| format!("serve: {e}"))?;
        Ok(callee.recorded_remaps)
    });

    let mut client = UnixStream::connect(&sock_path).map_err(|e| format!("connect: {e}"))?;
    let pid = 4242;
    let old_uuid = [0x11u8; 16];
    let new_uuid = [0x22u8; 16];

    let check = |stream: &mut UnixStream, seq: u64, kind: RequestKind, expected: ResponseBody| {
        let resp = send_and_recv(stream, &Request { seq, pid, kind })?;
        if resp.seq != seq {
            return Err(format!("seq mismatch: expected {seq}, got {}", resp.seq));
        }
        if resp.body != expected {
            return Err(format!("expected {expected:?}, got {:?}", resp.body));
        }
        Ok(())
    };

    check(
        &mut client,
        1,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Running),
    )?;
    check(
        &mut client,
        2,
        RequestKind::GetRestoreThreadId,
        ResponseBody::RestoreThreadId(Some(14242)),
    )?;
    // Out-of-order checkpoint while Running returns CUDA_ERROR_ILLEGAL_STATE and keeps connection.
    let ooo = send_and_recv(
        &mut client,
        &Request {
            seq: 3,
            pid,
            kind: RequestKind::Checkpoint,
        },
    )?;
    if !matches!(
        ooo.body,
        ResponseBody::CudaError {
            code: CUDA_ERROR_ILLEGAL_STATE,
            ..
        }
    ) {
        return Err(format!("expected illegal state error, got {:?}", ooo.body));
    }

    check(
        &mut client,
        4,
        RequestKind::Lock { timeout_ms: 5000 },
        ResponseBody::Ack,
    )?;
    check(
        &mut client,
        5,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Locked),
    )?;
    check(&mut client, 6, RequestKind::Checkpoint, ResponseBody::Ack)?;
    check(
        &mut client,
        7,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Checkpointed),
    )?;
    check(
        &mut client,
        8,
        RequestKind::Restore {
            uuid_pairs: vec![(old_uuid, new_uuid)],
        },
        ResponseBody::Ack,
    )?;
    check(
        &mut client,
        9,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Locked),
    )?;
    check(&mut client, 10, RequestKind::Unlock, ResponseBody::Ack)?;
    check(
        &mut client,
        11,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Running),
    )?;

    drop(client);
    let remaps = server
        .join()
        .map_err(|_| "server thread panicked".to_owned())??;
    if remaps != vec![(pid, vec![(old_uuid, new_uuid)])] {
        return Err(format!("unexpected recorded remaps: {remaps:?}"));
    }

    println!("cuda_checkpoint_callee --self-test: PASS");
    Ok(())
}

pub fn run() -> i32 {
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    if args.self_test {
        return match run_self_test() {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("cuda_checkpoint_callee --self-test failed: {err}");
                1
            }
        };
    }

    let Some(socket_path) = args.socket else {
        eprintln!("--socket <path> or --self-test is required\n{USAGE}");
        return 2;
    };

    let result = if args.scripted {
        let mut callee = ScriptedCallee::new(args.timeout_pid, args.exit_on_op, args.record_file);
        serve_socket(&socket_path, args.once, &mut callee)
    } else {
        let mut lib = match LibcudaCheckpoint::open() {
            Ok(lib) => lib,
            Err(err) => {
                eprintln!("failed to open libcuda.so.1: {err}");
                return 1;
            }
        };
        serve_socket(&socket_path, args.once, &mut lib)
    };

    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("cuda_checkpoint_callee error: {err}");
            1
        }
    }
}
