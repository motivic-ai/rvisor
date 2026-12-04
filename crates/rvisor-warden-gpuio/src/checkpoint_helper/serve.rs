//! `RVGC` v1 socket server and loopback `--self-test` for `rvisor-gpu-checkpoint serve`.

#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::thread;

#[cfg(unix)]
use crate::checkpoint_caller::{
    CudaCheckpointCallee, FRAME_HEADER_LEN, FrameHeader, Request, RequestKind, Response,
    ResponseBody, serve,
};
#[cfg(unix)]
use crate::cuda_checkpoint::{
    CUDA_ERROR_ILLEGAL_STATE, CuCheckpointState, CudaCheckpointError, LibcudaCheckpoint,
    validate_pid,
};

#[cfg(unix)]
use super::{EXIT_FAILED, EXIT_NOT_SUPPORTED, EXIT_OK, ServeArgs, is_not_supported_err};
#[cfg(not(unix))]
use super::{EXIT_NOT_SUPPORTED, ServeArgs};

#[cfg(unix)]
type UuidPair = ([u8; 16], [u8; 16]);
#[cfg(unix)]
type RecordedRemap = (i32, Vec<UuidPair>);

/// Minimal private loopback callee used solely by `serve --self-test`.
///
/// Performs no fault injection, no filesystem writes, and no external socket binds.
#[cfg(unix)]
#[derive(Default)]
struct SelfTestCallee {
    states: BTreeMap<i32, CuCheckpointState>,
    recorded_remaps: Vec<RecordedRemap>,
}

#[cfg(unix)]
impl SelfTestCallee {
    fn current_state(&self, pid: i32) -> CuCheckpointState {
        self.states
            .get(&pid)
            .copied()
            .unwrap_or(CuCheckpointState::Running)
    }
}

#[cfg(unix)]
impl CudaCheckpointCallee for SelfTestCallee {
    fn get_state(&mut self, pid: i32) -> Result<CuCheckpointState, CudaCheckpointError> {
        validate_pid(pid)?;
        Ok(self.current_state(pid))
    }

    fn get_restore_tid(&mut self, pid: i32) -> Result<Option<u32>, CudaCheckpointError> {
        validate_pid(pid)?;
        Ok(Some((pid as u32).saturating_add(10_000).max(1)))
    }

    fn lock(&mut self, pid: i32, _timeout_ms: u32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        if self.current_state(pid) != CuCheckpointState::Running {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Locked);
        Ok(())
    }

    fn checkpoint(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        if self.current_state(pid) != CuCheckpointState::Locked {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Checkpointed);
        Ok(())
    }

    fn restore(&mut self, pid: i32, uuid_pairs: &[UuidPair]) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        if self.current_state(pid) != CuCheckpointState::Checkpointed {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.recorded_remaps.push((pid, uuid_pairs.to_vec()));
        self.states.insert(pid, CuCheckpointState::Locked);
        Ok(())
    }

    fn unlock(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        if self.current_state(pid) != CuCheckpointState::Locked {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.remove(&pid);
        Ok(())
    }
}

#[cfg(unix)]
fn serve_socket<C: CudaCheckpointCallee>(
    socket_path: &Path,
    once: bool,
    callee: &mut C,
) -> io::Result<()> {
    let listener = UnixListener::bind(socket_path)?;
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

#[cfg(unix)]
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

#[cfg(unix)]
pub fn run_serve_self_test() -> Result<(), String> {
    let (mut client, mut server_reader) =
        UnixStream::pair().map_err(|e| format!("socketpair: {e}"))?;
    let mut server_writer = server_reader
        .try_clone()
        .map_err(|e| format!("clone: {e}"))?;

    let server = thread::spawn(move || -> Result<Vec<RecordedRemap>, String> {
        let mut callee = SelfTestCallee::default();
        serve(&mut server_reader, &mut server_writer, &mut callee)
            .map_err(|e| format!("serve: {e}"))?;
        Ok(callee.recorded_remaps)
    });

    let (pid, old_uuid, new_uuid) = (4242, [0x11u8; 16], [0x22u8; 16]);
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

    for (seq, kind, expected) in [
        (
            1,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Running),
        ),
        (
            2,
            RequestKind::GetRestoreThreadId,
            ResponseBody::RestoreThreadId(Some(14242)),
        ),
    ] {
        check(&mut client, seq, kind, expected)?;
    }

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

    for (seq, kind, expected) in [
        (4, RequestKind::Lock { timeout_ms: 5000 }, ResponseBody::Ack),
        (
            5,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Locked),
        ),
        (6, RequestKind::Checkpoint, ResponseBody::Ack),
        (
            7,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Checkpointed),
        ),
        (
            8,
            RequestKind::Restore {
                uuid_pairs: vec![(old_uuid, new_uuid)],
            },
            ResponseBody::Ack,
        ),
        (
            9,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Locked),
        ),
        (10, RequestKind::Unlock, ResponseBody::Ack),
        (
            11,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Running),
        ),
    ] {
        check(&mut client, seq, kind, expected)?;
    }

    drop(client);
    let remaps = server
        .join()
        .map_err(|_| "server thread panicked".to_owned())??;
    if remaps != vec![(pid, vec![(old_uuid, new_uuid)])] {
        return Err(format!("unexpected recorded remaps: {remaps:?}"));
    }
    Ok(())
}

#[cfg(unix)]
fn open_serve_libcuda() -> Result<LibcudaCheckpoint, i32> {
    LibcudaCheckpoint::open().map_err(|err| {
        eprintln!("failed to open libcuda.so.1: {err}");
        if is_not_supported_err(&err) {
            EXIT_NOT_SUPPORTED
        } else {
            EXIT_FAILED
        }
    })
}

#[cfg(unix)]
fn finish_serve_result(result: io::Result<()>) -> i32 {
    match result {
        Ok(()) => EXIT_OK,
        Err(err) => {
            eprintln!("rvisor-gpu-checkpoint serve error: {err}");
            EXIT_FAILED
        }
    }
}

#[cfg(unix)]
pub(super) fn run_serve(args: ServeArgs) -> i32 {
    match args {
        ServeArgs::SelfTest => match run_serve_self_test() {
            Ok(()) => {
                println!("rvisor-gpu-checkpoint serve --self-test: PASS");
                EXIT_OK
            }
            Err(err) => {
                eprintln!("rvisor-gpu-checkpoint serve --self-test failed: {err}");
                EXIT_FAILED
            }
        },
        #[cfg(feature = "test-hooks")]
        ServeArgs::Socket {
            socket,
            scripted,
            once,
            timeout_pid,
            exit_on_op,
            record_file,
        } => {
            let result = if scripted {
                let mut callee =
                    super::test_hooks::ScriptedCallee::new(timeout_pid, exit_on_op, record_file);
                serve_socket(&socket, once, &mut callee)
            } else {
                let mut lib = match open_serve_libcuda() {
                    Ok(lib) => lib,
                    Err(code) => return code,
                };
                serve_socket(&socket, once, &mut lib)
            };
            finish_serve_result(result)
        }
        #[cfg(not(feature = "test-hooks"))]
        ServeArgs::Socket { socket } => {
            let mut lib = match open_serve_libcuda() {
                Ok(lib) => lib,
                Err(code) => return code,
            };
            finish_serve_result(serve_socket(&socket, false, &mut lib))
        }
    }
}

#[cfg(not(unix))]
pub(super) fn run_serve(_args: ServeArgs) -> i32 {
    eprintln!("rvisor-gpu-checkpoint serve is only supported on Unix");
    EXIT_NOT_SUPPORTED
}
