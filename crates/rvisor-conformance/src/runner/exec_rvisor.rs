use std::fs::{self, File};
#[cfg(unix)]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::thread;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
#[cfg(unix)]
use rvisor_protocol::{
    Attempt, ExitReason, FrameHeader, JobId, MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION,
    PlacementEpoch, WardenControlMessage, WardenStartColdBoot, WardenTerminate,
    is_supported_version,
};

use super::proc_tree::ChildGuard;
#[cfg(unix)]
use super::read_capped;
use super::{ExecOutcome, exit_status_to_outcome};

/// Guest directory holding the staged test binary and `helpers/`.
const GUEST_BINS: &str = "/conformance";
const BUSYBOX_APPLETS: [&str; 8] = ["sh", "true", "false", "sleep", "echo", "cat", "env", "ls"];

/// Lays out the direct-mode guest root under `root`: the test binary in
/// [`GUEST_BINS`], `helpers` (only for binaries that need them: the warden copies the
/// root into memory at every start) in its `helpers/`, and `busybox` as `/bin/busybox`
/// with the applets linked to it, and a one-line `/etc/passwd` (`lseek_test` reads
/// it). `/tmp` needs nothing: the warden mounts a tmpfs there. Returns the test
/// binary's guest path.
pub(super) fn stage_guest_root(
    root: &Path,
    binary: &Path,
    helpers_dir: Option<&Path>,
    busybox: Option<&Path>,
) -> Result<PathBuf, String> {
    let guest_bins = Path::new(GUEST_BINS);
    let bins = root.join(guest_bins.strip_prefix("/").unwrap_or(guest_bins));
    let helpers = bins.join("helpers");
    fs::create_dir_all(&helpers).map_err(|e| format!("create guest root: {e}"))?;
    let name = binary.file_name().ok_or("test binary has no file name")?;
    link_or_copy(binary, &bins.join(name))?;
    if let Some(entries) = helpers_dir.and_then(|dir| fs::read_dir(dir).ok()) {
        for entry in entries.flatten() {
            link_or_copy(&entry.path(), &helpers.join(entry.file_name()))?;
        }
    }
    fs::create_dir_all(root.join("etc")).map_err(|e| format!("create guest /etc: {e}"))?;
    fs::write(root.join("etc/passwd"), "root:x:0:0:root:/root:/bin/sh\n")
        .map_err(|e| format!("write guest /etc/passwd: {e}"))?;
    if let Some(busybox) = busybox {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).map_err(|e| format!("create guest /bin: {e}"))?;
        link_or_copy(busybox, &bin.join("busybox"))?;
        for applet in BUSYBOX_APPLETS {
            std::os::unix::fs::symlink("busybox", bin.join(applet))
                .map_err(|e| format!("link guest /bin/{applet}: {e}"))?;
        }
    }
    Ok(guest_bins.join(name))
}

fn link_or_copy(src: &Path, dst: &Path) -> Result<(), String> {
    fs::hard_link(src, dst)
        .or_else(|_| fs::copy(src, dst).map(drop))
        .map_err(|e| format!("stage {} into guest root: {e}", src.display()))
}

/// Direct standalone execution mode agreed on Issue #6:
/// `rvisor-warden --rootfs <root> --run <guest-path> [-- <guest-args...>]`, with
/// the root from [`stage_guest_root`] and the temporary directory at the guest's `/tmp`.
///
/// The warden exits with the guest exit code, or `128 + signo` if killed by an
/// uncaught signal.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_rvisor_direct(
    warden_bin: &Path,
    platform: Option<&str>,
    root: &Path,
    guest_binary: &Path,
    args: &[String],
    host_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<ExecOutcome, String> {
    let stdout_file = File::create(stdout_path).map_err(|e| format!("create stdout log: {e}"))?;
    let stderr_file = File::create(stderr_path).map_err(|e| format!("create stderr log: {e}"))?;

    let mut cmd = Command::new(warden_bin);
    if let Some(p) = platform {
        cmd.env("RVISOR_PLATFORM", p);
    }
    cmd.arg("--rootfs").arg(root).arg("--run").arg(guest_binary);
    if !args.is_empty() {
        cmd.arg("--").args(args);
    }
    cmd.current_dir(host_dir)
        .env("TEST_TMPDIR", "/tmp")
        .env("TMPDIR", "/tmp")
        .env("RVISOR_RUNFILES_DIR", GUEST_BINS)
        .env("TEST_SRCDIR", GUEST_BINS)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", warden_bin.display()))?;
    let mut guard = ChildGuard::new(child);

    match guard.wait_with_timeout(timeout)? {
        Some(status) => {
            let mut outcome = exit_status_to_outcome(status);
            if outcome.signal.is_none()
                && let Some(code) = outcome.exit_code
                && (129..=192).contains(&code)
            {
                let sig = code - 128;
                outcome.signal = Some(sig);
                outcome.extra_diag = Some(format!(
                    "guest terminated by signal {sig} (warden exit code {code})"
                ));
            }
            Ok(outcome)
        }
        None => Ok(ExecOutcome {
            exit_code: None,
            signal: Some(9),
            timed_out: true,
            extra_diag: Some(format!(
                "rvisor-warden --run timed out after {}s",
                timeout.as_secs()
            )),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_rvisor_control_socket(
    warden_bin: &Path,
    platform: Option<&str>,
    binary: &Path,
    binary_name: &str,
    args: &[String],
    test_tmpdir: &Path,
    bins_dir: &Path,
    work_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<ExecOutcome, String> {
    #[cfg(not(unix))]
    {
        let _ = (
            warden_bin,
            platform,
            binary,
            binary_name,
            args,
            test_tmpdir,
            bins_dir,
            work_dir,
            stdout_path,
            stderr_path,
            timeout,
        );
        return Err("rvisor warden control-socket runner requires Unix domain sockets".into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;

        let sock_path = work_dir.join("warden.sock");
        let blob_dir = work_dir.join("blobs");
        let journal_path = work_dir.join("exit.journal");

        // Populate a B0 `LocalDirStore` with the static ELF image data blob and
        // its `ColdBootSpec` index blob naming the image blob, argv, and env.
        let store = LocalDirStore::open(&blob_dir)
            .map_err(|e| format!("open local blob store {}: {e}", blob_dir.display()))?;
        let image_bytes =
            fs::read(binary).map_err(|e| format!("read binary {}: {e}", binary.display()))?;
        let (image_blob, _) = store
            .put_data(&image_bytes)
            .map_err(|e| format!("store image blob: {e}"))?;
        let mut argv = vec![binary_name.to_string()];
        argv.extend(args.iter().cloned());
        let env = vec![
            format!("TEST_TMPDIR={}", test_tmpdir.display()),
            format!("TMPDIR={}", test_tmpdir.display()),
            format!("RVISOR_RUNFILES_DIR={}", bins_dir.display()),
            format!("TEST_SRCDIR={}", bins_dir.display()),
        ];
        let spec = ColdBootSpec {
            image: image_blob,
            argv,
            env,
            tty: false,
            options: Default::default(),
        };
        let (spec_blob, _) = store
            .put_cold_boot_spec(&spec)
            .map_err(|e| format!("store cold-boot Spec blob: {e}"))?;

        let stdout_file =
            File::create(stdout_path).map_err(|e| format!("create stdout log: {e}"))?;
        let stderr_file =
            File::create(stderr_path).map_err(|e| format!("create stderr log: {e}"))?;

        let mut cmd = Command::new(warden_bin);
        if let Some(p) = platform {
            cmd.env("RVISOR_PLATFORM", p);
        }
        let child = cmd
            .arg("--control-socket")
            .arg(&sock_path)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--exit-journal")
            .arg(&journal_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", warden_bin.display()))?;
        let mut guard = ChildGuard::new(child);

        // Wait for warden to bind its listening Unix control socket.
        let connect_deadline = Instant::now() + Duration::from_secs(3).min(timeout);
        let mut stream = loop {
            match UnixStream::connect(&sock_path) {
                Ok(s) => break s,
                Err(_) if Instant::now() < connect_deadline => {
                    if let Some(child) = guard.child.as_mut()
                        && let Ok(Some(st)) = child.try_wait()
                    {
                        guard.child = None;
                        let stderr_tail = read_capped(stderr_path, 1024);
                        return Err(format!(
                            "rvisor-warden exited before binding control socket ({st}): {}",
                            stderr_tail.trim()
                        ));
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(e) => {
                    return Err(format!(
                        "rvisor-warden did not bind control socket {}: {e}",
                        sock_path.display()
                    ));
                }
            }
        };

        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let deadline = Instant::now() + timeout;

        // 1. Negotiate wire protocol version via Hello / HelloAck (PR #44).
        let hello = WardenControlMessage::Hello {
            min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        };
        let hello_frame = hello
            .encode_frame(1)
            .map_err(|e| format!("encode Hello: {e}"))?;
        stream
            .write_all(&hello_frame)
            .map_err(|e| format!("write Hello: {e}"))?;

        let negotiated_version = match read_warden_frame_until(&mut stream, deadline)? {
            Some(WardenControlMessage::HelloAck {
                negotiated_protocol_version,
            }) => {
                if !is_supported_version(negotiated_protocol_version) {
                    return Err(format!(
                        "warden negotiated unsupported protocol version {negotiated_protocol_version}"
                    ));
                }
                negotiated_protocol_version
            }
            Some(WardenControlMessage::Error { code, message }) => {
                return Err(format!(
                    "warden rejected Hello with Error({code}): {message}"
                ));
            }
            Some(other) => {
                return Err(format!("unexpected warden response to Hello: {other:?}"));
            }
            None => {
                return Ok(ExecOutcome {
                    exit_code: None,
                    signal: Some(9),
                    timed_out: true,
                    extra_diag: Some(format!(
                        "warden timed out during Hello handshake after {}s",
                        timeout.as_secs()
                    )),
                });
            }
        };

        // 2. Send spec-only StartColdBoot using the negotiated wire version.
        static JOB_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let start_msg = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
            job_id: JobId::new(1, seq),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
        });
        let frame = start_msg
            .encode_frame_with_version(negotiated_version, 2)
            .map_err(|e| format!("encode StartColdBoot: {e}"))?;
        stream
            .write_all(&frame)
            .map_err(|e| format!("write StartColdBoot: {e}"))?;

        // 3. Expect Ready (or immediate Exited/Error).
        let first = read_warden_frame_until(&mut stream, deadline)?;
        let exit_record = match first {
            Some(WardenControlMessage::Ready) => {
                // 4. Wait for Exited (or Error) until deadline.
                loop {
                    match read_warden_frame_until(&mut stream, deadline)? {
                        Some(WardenControlMessage::GuestReady) => continue,
                        Some(WardenControlMessage::Exited(rec)) => break Some(rec),
                        Some(WardenControlMessage::Error { code, message }) => {
                            return Err(format!("warden returned Error({code}): {message}"));
                        }
                        Some(other) => {
                            return Err(format!(
                                "unexpected warden message after Ready: {other:?}"
                            ));
                        }
                        None => break None,
                    }
                }
            }
            Some(WardenControlMessage::Exited(rec)) => Some(rec),
            Some(WardenControlMessage::Error { code, message }) => {
                return Err(format!("warden returned Error({code}): {message}"));
            }
            Some(other) => {
                return Err(format!(
                    "unexpected warden response to StartColdBoot: {other:?}"
                ));
            }
            None => None,
        };

        if let Some(rec) = exit_record {
            let _ = guard.wait_with_timeout(Duration::from_secs(2));
            let (exit_code, signal, extra_diag) = match rec.reason {
                ExitReason::Exited => (Some(rec.exit_code), None, None),
                ExitReason::Signaled => (None, Some(rec.exit_code), None),
                ExitReason::Killed => (
                    None,
                    Some(9),
                    Some(format!("warden reported Killed (code={})", rec.exit_code)),
                ),
                ExitReason::Failed => (
                    Some(if rec.exit_code == 0 {
                        -1
                    } else {
                        rec.exit_code
                    }),
                    None,
                    Some(format!("warden reported Failed (code={})", rec.exit_code)),
                ),
                ExitReason::Moved => (None, None, Some("warden reported Moved".into())),
            };
            Ok(ExecOutcome {
                exit_code,
                signal,
                timed_out: false,
                extra_diag,
            })
        } else {
            // Timed out: politely ask warden to terminate, then RAII guard reaps.
            if let Ok(term_frame) =
                WardenControlMessage::Terminate(WardenTerminate { grace_ms: 500 })
                    .encode_frame_with_version(negotiated_version, 3)
            {
                let _ = stream.write_all(&term_frame);
            }
            let _ = guard.wait_with_timeout(Duration::from_secs(1));
            Ok(ExecOutcome {
                exit_code: None,
                signal: Some(9),
                timed_out: true,
                extra_diag: Some(format!("warden timed out after {}s", timeout.as_secs())),
            })
        }
    }
}

#[cfg(unix)]
fn read_warden_frame_until(
    stream: &mut std::os::unix::net::UnixStream,
    deadline: Instant,
) -> Result<Option<WardenControlMessage>, String> {
    let now = Instant::now();
    if now >= deadline {
        return Ok(None);
    }
    let _ = stream.set_read_timeout(Some(deadline.saturating_duration_since(now)));
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    if let Err(e) = stream.read_exact(&mut hdr_buf) {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            return Ok(None);
        }
        return Err(format!("read warden frame header failed: {e}"));
    }
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| format!("decode frame header: {e}"))?;
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let _ = stream.set_read_timeout(Some(deadline.saturating_duration_since(now)));
        if let Err(e) = stream.read_exact(&mut payload) {
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) {
                return Ok(None);
            }
            return Err(format!("read warden frame payload failed: {e}"));
        }
        full.extend_from_slice(&payload);
    }
    let (_, msg) = WardenControlMessage::decode_frame(&full)
        .map_err(|e| format!("decode warden frame: {e}"))?;
    Ok(Some(msg))
}
