#[cfg(unix)]
use std::env;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::{Path, PathBuf};

#[cfg(unix)]
use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader, HashAlgorithm, JobId,
    PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION, RuntimeControlMessage,
    RuntimeSnapshotCommitted, SnapshotMode, SnapshotParts, SpawnMode,
};

#[cfg(unix)]
const ENV_MOCK_SOCK: &str = "RVISOR_BENCH_MOCK_WARDEN_SOCK";
#[cfg(unix)]
const ENV_MOCK_BYTES: &str = "RVISOR_BENCH_MOCK_WARDEN_BYTES";

/// Write a POSIX shell wrapper that forwards `--run <bin> [-- args...]` directly to `<bin>`
/// and delegates `--control-socket <sock> ...` to the current integration test binary's
/// `mock_warden_control_socket_helper` entrypoint speaking real `RuntimeControlMessage` frames.
#[cfg(unix)]
pub fn write_mock_warden_script(dir: &Path, name: &str, bytes_written: u64) -> PathBuf {
    let exe = env::current_exe().expect("resolve test executable");
    let exe_str = exe.to_str().expect("UTF-8 test executable path");
    let escaped_exe = exe_str.replace('\'', "'\\''");
    let path = dir.join(name);
    let script = format!(
        "#!/bin/sh\n\
         set -eu\n\
         if [ \"${{1:-}}\" = \"--run\" ]; then\n\
           BIN=\"$2\"\n\
           shift 2\n\
           if [ \"${{1:-}}\" = \"--\" ]; then shift; fi\n\
           exec \"$BIN\" \"$@\"\n\
         fi\n\
         SOCK=\"\"\n\
         while [ \"$#\" -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --control-socket=*) SOCK=\"${{1#--control-socket=}}\"; shift ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         if [ -z \"$SOCK\" ]; then\n\
           echo \"mock-warden: missing --control-socket\" >&2\n\
           exit 2\n\
         fi\n\
         exec env {ENV_MOCK_SOCK}=\"$SOCK\" {ENV_MOCK_BYTES}=\"{bytes_written}\" '{escaped_exe}' --exact mock_warden_control_socket_helper --nocapture\n"
    );
    fs::write(&path, script).expect("write mock warden script");
    let mut perms = fs::metadata(&path).expect("stat mock warden").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).expect("chmod mock warden");
    path
}

#[cfg(unix)]
fn read_frame(stream: &mut UnixStream) -> (u64, RuntimeControlMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read mock header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode mock header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    full.resize(FrameHeader::WIRE_LEN + hdr.payload_len as usize, 0);
    stream
        .read_exact(&mut full[FrameHeader::WIRE_LEN..])
        .expect("read mock payload");
    let (header, msg) = RuntimeControlMessage::decode_frame(&full).expect("decode mock frame");
    (header.correlation_id, msg)
}

#[cfg(unix)]
fn write_frame(stream: &mut UnixStream, seq: u64, msg: &RuntimeControlMessage) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, seq)
        .expect("encode mock frame");
    stream.write_all(&frame).expect("write mock frame");
}

#[cfg(unix)]
fn exit_record(
    job_id: JobId,
    worker_id: u64,
    epoch: PlacementEpoch,
    attempt: Attempt,
    reason: ExitReason,
) -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason,
        worker_id,
        epoch,
        attempt,
        exit_code: 0,
        exited_at_unix_ms: 1,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

/// Entrypoint for the `mock_warden_control_socket_helper` test function.
///
/// Returns immediately when `RVISOR_BENCH_MOCK_WARDEN_SOCK` is unset (normal test runs).
#[cfg(unix)]
pub fn run_mock_warden_from_env() {
    let Some(sock_os) = env::var_os(ENV_MOCK_SOCK) else {
        return;
    };
    let sock_path = PathBuf::from(sock_os);
    let bytes_written: u64 = env::var(ENV_MOCK_BYTES)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(262_144);

    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind mock warden control socket");
    let (mut conn, _) = listener.accept().expect("accept control connection");

    let (seq, hello) = read_frame(&mut conn);
    assert!(
        matches!(hello, RuntimeControlMessage::Hello { .. }),
        "expected Hello, got {hello:?}"
    );
    write_frame(
        &mut conn,
        seq,
        &RuntimeControlMessage::HelloAck {
            negotiated_protocol_version: PROTOCOL_VERSION,
        },
    );

    let (seq, start) = read_frame(&mut conn);
    match start {
        RuntimeControlMessage::StartColdBoot(req) => {
            write_frame(&mut conn, seq, &RuntimeControlMessage::Ready);
            println!("ready");
            let _ = io::stdout().flush();

            let (seq, snap) = read_frame(&mut conn);
            match snap {
                RuntimeControlMessage::Snapshot(s) => {
                    assert_eq!(s.mode, SnapshotMode::Stop);
                    assert_eq!(s.parts, SnapshotParts::FS_AND_MEMORY);
                }
                other => panic!("expected Snapshot, got {other:?}"),
            }
            let manifest = BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xde; 32],
            );
            write_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::SnapshotCommitted(RuntimeSnapshotCommitted {
                    manifest,
                    captured_parts: SnapshotParts::FS_AND_MEMORY,
                    bytes_written,
                }),
            );

            let (seq, term) = read_frame(&mut conn);
            assert!(
                matches!(term, RuntimeControlMessage::Terminate(_)),
                "expected Terminate, got {term:?}"
            );
            write_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::Exited(exit_record(
                    req.job_id,
                    req.worker_id,
                    req.epoch,
                    req.attempt,
                    ExitReason::Moved,
                )),
            );
        }
        RuntimeControlMessage::StartFromManifest(req) => {
            assert_eq!(req.mode, SpawnMode::Resume);
            write_frame(&mut conn, seq, &RuntimeControlMessage::Ready);

            let (seq, term) = read_frame(&mut conn);
            assert!(
                matches!(term, RuntimeControlMessage::Terminate(_)),
                "expected Terminate, got {term:?}"
            );
            write_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::Exited(exit_record(
                    req.job_id,
                    req.worker_id,
                    req.epoch,
                    req.attempt,
                    ExitReason::Killed,
                )),
            );
        }
        other => panic!("unexpected start message: {other:?}"),
    }

    drop(conn);
    drop(listener);
    let _ = fs::remove_file(&sock_path);
}
